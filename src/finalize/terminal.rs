//! Replay explicit completion and abort independently of any landing executor.
use super::*;
use crate::board::{
    AbortBuildStats, Change, assignments::Pin, coordination::ResetGuard, terminal::unresolved,
};
use crate::context::{Identity, RuntimeContext};
use crate::worktree_lock::WorktreeLock;
use anyhow::ensure;
use rusqlite::{Connection, OptionalExtension, params};

pub(crate) struct Profile {
    pub identity: Identity,
    trackers: Vec<(PathBuf, Config)>,
}
impl Profile {
    pub fn capture(ctx: &RuntimeContext) -> Self {
        let p = ctx.current();
        Self {
            identity: ctx.identity.clone(),
            trackers: p
                .trackers
                .keys()
                .filter_map(|k| p.tracker_config(k).ok())
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Landing {
    pub name: String,
    pub change_id: String,
    pub target_branch: String,
    pub merged_sha: Option<String>,
}
impl std::fmt::Display for Landing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} ({}) → {} at {}",
            self.name,
            self.change_id,
            self.target_branch,
            self.merged_sha.as_deref().unwrap_or("unknown SHA")
        )
    }
}

pub fn landed(board: &Board, id: &str) -> Result<Vec<Landing>> {
    let mut out = vec![];
    for c in board.list_changes(id)? {
        if c.landing_state == "merged" {
            let j = Board::journal_for(board.conn(), &c.id)?.context("missing landing journal")?;
            out.push(Landing {
                name: c.name,
                change_id: c.id,
                target_branch: c.target_branch,
                merged_sha: j.merged_sha,
            });
        }
    }
    Ok(out)
}

#[derive(Serialize, Deserialize, Default)]
pub struct Cleanup {
    pub removed: bool,
    pub deleted: bool,
    pub warning: Option<String>,
}

pub struct State {
    pub stats: AbortBuildStats,
    pub summary: Option<String>,
    pub pending: bool,
    pub cleanup: Cleanup,
    actor: String,
    ticket: Option<String>,
    pending_intake: Vec<String>,
}
pub fn state(db: &Connection, id: &str) -> Result<State> {
    let mut stmt = db.prepare("SELECT * FROM build_terminals WHERE build_id=?")?;
    let mut rows = stmt.query([id])?;
    let r = rows.next()?.context("missing terminal journal")?;
    let mut stats: AbortBuildStats = serde_json::from_str(&r.get::<_, String>("stats")?)?;
    if let Some(error) = r.get::<_, Option<String>>("last_error")? {
        stats.warnings.push(error)
    }
    let mut cleanup = Cleanup::default();
    let mut cleanup_rows = db.prepare(
        "SELECT result FROM terminal_cleanup WHERE build_id=? AND state='done' ORDER BY change_id",
    )?;
    for result in cleanup_rows.query_map([id], |r| r.get::<_, String>(0))? {
        let c: Cleanup = serde_json::from_str(&result?)?;
        cleanup.removed |= c.removed;
        cleanup.deleted |= c.deleted;
        stats.warnings.extend(c.warning);
    }
    Ok(State {
        stats,
        cleanup,
        summary: r.get("summary")?,
        pending: r.get::<_, Option<String>>("completed_at")?.is_none(),
        actor: r.get("actor")?,
        ticket: if r.get::<_, String>("ticket_state")? == "pending" {
            r.get("ticket_action")?
        } else {
            None
        },
        pending_intake: if r.get::<_, String>("intake_state")? == "pending" {
            serde_json::from_str(&r.get::<_, String>("owed_intake_json")?)?
        } else {
            Vec::new()
        },
    })
}

pub fn execute(
    board: &mut Board,
    env: FinalizeEnv<'_>,
    profile: Option<&Profile>,
    build: Build,
    ctx: &FinalizeCtx<'_>,
    reset: Option<&ResetGuard>,
) -> Result<bool> {
    let claim = FinalizeClaim {
        slug: build.slug.clone(),
        token: ctx.claimant.token(),
    };
    if !matches!(
        board.acquire_finalize_claim(ctx.guard(), &claim)?,
        Guarded::Done(ClaimOutcome::Acquired)
    ) {
        return Ok(false);
    }
    let mut run = Run {
        board,
        env,
        ctx,
        claim,
        build,
        warnings: vec![],
        deferred: None,
    };
    let result = run.terminal_steps(profile, reset);
    let _ = run.board.release_finalize_claim(&run.claim);
    result
}

impl Run<'_, '_> {
    fn terminal_steps(
        &mut self,
        profile: Option<&Profile>,
        reset: Option<&ResetGuard>,
    ) -> Result<bool> {
        let id = self.build.id.clone();
        let state = state(self.board.conn(), &id)?;
        if !state.pending || self.ctx.stopped() {
            return Ok(false);
        }
        let landings = landed(self.board, &id)?;
        if !matches!(
            self.ctx
                .cleaner
                .check(self.board, &self.build, self.ctx.guard())?,
            Gate::Clear
        ) {
            return Ok(false);
        }
        for c in self.board.list_changes(&id)? {
            if !self
                .board
                .conn()
                .prepare("SELECT 1 FROM terminal_cleanup WHERE change_id=? AND state='pending'")?
                .exists([&c.id])?
            {
                continue;
            }
            fire(
                self.ctx.hooks.as_ref(),
                FinalizePoint::BeforeStep(FinalizeStep::Cleanup),
            )?;
            let Some(result) = self.clean_change(&c, profile)? else {
                return Ok(false);
            };
            let published = self.guarded(|tx, _| {
                tx.execute(
                    "UPDATE terminal_cleanup SET state='done',result=?
                     WHERE build_id=? AND change_id=? AND state='pending'",
                    params![serde_json::to_string(&result)?, id, c.id],
                )?;
                Ok(())
            })?;
            if published.is_err() {
                return Ok(false);
            }
            fire(
                self.ctx.hooks.as_ref(),
                FinalizePoint::AfterStep(FinalizeStep::Cleanup),
            )?;
        }
        let tracker = match (profile, &self.build.ticket_id) {
            (Some(p), Some(tid)) if state.ticket.is_some() || !state.pending_intake.is_empty() => {
                let source: String = self.board.conn().query_row(
                    "SELECT source_id FROM tickets WHERE id=?",
                    [tid],
                    |r| r.get(0),
                )?;
                let (root, config) = p
                    .trackers
                    .iter()
                    .find(|(_, c)| c.tickets.source_id().0 == source)
                    .context("terminal tracker binding missing")?;
                FinalizeEnv {
                    repo_root: root,
                    config,
                }
            }
            _ => self.env,
        };
        if let Some(action) = state.ticket.as_deref() {
            fire(
                self.ctx.hooks.as_ref(),
                FinalizePoint::BeforeStep(FinalizeStep::Ticket),
            )?;
            if !self.terminal_ticket(tracker, profile.is_some(), action, reset)? {
                return Ok(false);
            }
            fire(
                self.ctx.hooks.as_ref(),
                FinalizePoint::AfterStep(FinalizeStep::Ticket),
            )?;
        }
        if !state.pending_intake.is_empty() {
            self.board
                .bind_tracker(&tracker.config.tickets, profile.is_some())?;
            fire(
                self.ctx.hooks.as_ref(),
                FinalizePoint::BeforeStep(FinalizeStep::Intake),
            )?;
            let published = self.guarded(|tx, now| {
                let changed = tx.execute(
                    "UPDATE build_terminals SET intake_state='done'
                     WHERE build_id=? AND intake_state='pending'",
                    [&id],
                )?;
                if changed == 1 {
                    crate::board::finalize::announce_tx(
                        tx,
                        &state.pending_intake,
                        &tracker.config.tickets,
                        now,
                    )?;
                }
                Ok(())
            })?;
            if published.is_err() {
                return Ok(false);
            }
            fire(
                self.ctx.hooks.as_ref(),
                FinalizePoint::AfterStep(FinalizeStep::Intake),
            )?;
        }
        fire(
            self.ctx.hooks.as_ref(),
            FinalizePoint::BeforeStep(FinalizeStep::Notices),
        )?;
        let current = terminal::state(self.board.conn(), &id)?;
        let result = self.guarded(|tx, now| {
            let changed = tx.execute(
                "UPDATE build_terminals SET notices_state='done',completed_at=?
                 WHERE build_id=? AND notices_state='pending' AND ticket_state!='pending'
                   AND intake_state!='pending' AND NOT EXISTS(
                       SELECT 1 FROM terminal_cleanup WHERE build_id=? AND state='pending')",
                params![now, id, id],
            )?;
            if changed == 1 {
                audit(tx, current, &landings, now)?;
            }
            Ok(changed == 1)
        })?;
        fire(
            self.ctx.hooks.as_ref(),
            FinalizePoint::AfterStep(FinalizeStep::Notices),
        )?;
        Ok(result.unwrap_or(false))
    }

    fn terminal_ticket(
        &mut self,
        env: FinalizeEnv<'_>,
        profile: bool,
        action: &str,
        reset: Option<&ResetGuard>,
    ) -> Result<bool> {
        let id = self.build.id.clone();
        let tid = self.build.ticket_id.clone().context("missing ticket")?;
        self.board.bind_tracker(&env.config.tickets, profile)?;
        let wire = self.board.wire_id(&env.config.tickets, &tid)?;
        let acquired = if action == "ready" && reset.is_none() {
            Some(self.board.reserve_reset(&tid)?)
        } else {
            None
        };
        let reset = reset.or(acquired.as_ref());
        loop {
            if self.ctx.stopped() {
                return Ok(false);
            }
            let res = (|| -> Result<_> {
                let mut client = TicketAdapterClient::for_config(env.repo_root, env.config)?;
                if let Some(stop) = &self.ctx.stop {
                    client = client.with_stop(stop.clone())
                }
                let response = client.update_guarded(
                    &TicketUpdateParams {
                        id: wire.clone(),
                        status: Some(action.into()),
                        ..Default::default()
                    },
                    || {
                        if let Some(g) = reset {
                            g.check(&tid, &id)?
                        }
                        self.board.check_current_attempt(&tid, &id)?;
                        ensure!(
                            self.guarded(|_, _| Ok(()))?.is_ok(),
                            "lost finalization claim"
                        );
                        Ok(())
                    },
                )?;
                ensure!(
                    response.value.ticket.id == wire,
                    "adapter returned a different ticket"
                );
                Ok(response.value.ticket)
            })();
            if self.ctx.stopped() {
                return Ok(false);
            }
            match res {
                Ok(ticket) => {
                    fire(self.ctx.hooks.as_ref(), FinalizePoint::BeforeTicketPublish)?;
                    let projection = wire_ticket_to_board(
                        ticket,
                        &env.config.tickets.source,
                        &env.config.base_branch,
                    )
                    .ok();
                    let published=self.guarded(|tx,now|{
                        let changed=tx.execute(
                            "UPDATE build_terminals SET ticket_state='done',ticket_attempts=ticket_attempts+1,
                             last_error=NULL,next_attempt_at=NULL WHERE build_id=? AND ticket_state='pending'",
                            [&id],
                        )?;
                        if changed==1 && let Some(t)=projection {
                            Board::upsert_mirrored_ticket_fresh_in_tx(tx,&t,now)?;
                        }
                        Ok(())
                    })?;
                    return Ok(published.is_ok());
                }
                Err(e) => {
                    let warning = if action == "ready" {
                        format!(
                            "external ticket `{tid}` reset to `ready` failed after build abort committed: {e:#}"
                        )
                    } else {
                        format!("external ticket `{tid}` transition to done failed: {e:#}")
                    };
                    let outcome=self.guarded(|tx,_|{
                        let attempt:i64=tx.query_row(
                            "SELECT ticket_attempts+1 FROM build_terminals WHERE build_id=?",
                            [&id],|r|r.get(0),
                        )?;
                        let failed=action=="ready" || attempt>=TICKET_MAX_ATTEMPTS;
                        let retry=(!failed).then(|| {
                            let delay=TICKET_BACKOFF_BASE_SECS << (attempt-1);
                            (chrono::Utc::now()+chrono::Duration::seconds(delay)).to_rfc3339()
                        });
                        let status=if failed{"failed"}else{"pending"};
                        tx.execute(
                            "UPDATE build_terminals SET ticket_attempts=?,last_error=?,next_attempt_at=?,ticket_state=?
                             WHERE build_id=? AND ticket_state='pending'",
                            params![attempt,warning,retry,status,id],
                        )?;
                        Ok(failed)
                    })?;
                    let Ok(settled) = outcome else {
                        return Ok(false);
                    };
                    if settled || !self.ctx.ticket_inline_retries {
                        return Ok(settled);
                    }
                }
            }
        }
    }

    fn clean_change(&mut self, c: &Change, profile: Option<&Profile>) -> Result<Option<Cleanup>> {
        let mut result = Cleanup::default();
        if !c.owns_worktree {
            return Ok(Some(result));
        }
        let root = Path::new(&c.checkout_path);
        if let Some(p) = profile {
            ensure!(
                p.identity
                    .checkouts
                    .values()
                    .any(|b| b.main_root == root && b.common_dir == Path::new(&c.repository_id)),
                "missing checkout binding"
            );
        } else {
            ensure!(
                root == self.env.repo_root.canonicalize()?,
                "foreign checkout"
            )
        }
        let path = Path::new(&c.worktree_path);
        let Some(_lock) = cleanup_lock(
            self.board,
            c,
            profile
                .is_none()
                .then_some((root, self.build.slug.as_str())),
        )?
        else {
            return Ok(None);
        };
        fire(
            self.ctx.hooks.as_ref(),
            FinalizePoint::BeforeDestructiveGit(FinalizeStep::Cleanup),
        )?;
        let Ok(open) = step_tx_status(self.board.authorize_destructive_step(
            self.ctx.guard(),
            &self.claim,
            &self.build.id,
        )?) else {
            return Ok(None);
        };
        if !open.is_empty() {
            return Ok(None);
        }
        let opts = git::BoundedGit::new(CLEANUP_GIT_TIMEOUT).with_stop(self.ctx.stop.as_deref());
        let cleanup = (|| -> Result<()> {
            check_removal(self.board, c, root, opts).context("cleanup skipped")?;
            let existed = path.exists();
            git::remove_worktree_bounded(root, path, opts)?;
            result.removed = existed;
            let exists = git::branch_exists_bounded(root, &c.branch, opts)?;
            git::delete_branch_bounded(root, &c.branch, opts)?;
            result.deleted = exists;
            Ok(())
        })();
        if self.ctx.stopped() {
            return Ok(None);
        }
        if let Err(e) = cleanup {
            result.warning = Some(format!("worktree cleanup warning for {}: {e:#}", c.name))
        }
        Ok(Some(result))
    }
}

fn audit(
    tx: &rusqlite::Transaction<'_>,
    current: State,
    landings: &[Landing],
    now: &str,
) -> Result<()> {
    let b = &current.stats.build;
    let verb = if b.status == "merged" {
        "completed"
    } else {
        "aborted"
    };
    let mut body = format!("Build `{}` {verb} by `{}`", b.slug, current.actor);
    if let Some(s) = current.summary {
        body.push_str(&format!(": {s}"))
    }
    for l in landings {
        body.push_str(&format!("\nLanded {l}"))
    }
    for w in &current.stats.warnings {
        body.push_str(&format!("\n{w}"))
    }
    let attachments = b
        .ticket_id
        .iter()
        .map(|tid| Attachment {
            kind: "ticket".into(),
            reference: tid.clone(),
        })
        .collect::<Vec<_>>();
    let channels = channel_for_build_conn(tx, &b.id)?
        .into_iter()
        .chain(["general".into()]);
    for channel in channels {
        tx.execute_batch("SAVEPOINT terminal_audit")?;
        if let Err(err) = Board::post_message_with_options_tx(
            tx,
            &channel,
            None,
            &current.actor,
            &body,
            &attachments,
            PostOptions {
                suppress_mentions: true,
                build_id: Some(&b.id),
                ..notice_options()
            },
            now,
        ) {
            tx.execute_batch("ROLLBACK TO terminal_audit")?;
            if b.status == "merged" {
                return Err(err);
            }
            let warning = format!(
                "audit message post to #{channel} failed after build teardown committed: {err}"
            );
            tx.execute("UPDATE build_terminals SET stats=json_insert(stats,'$.warnings[#]',?) WHERE build_id=?",params![warning,b.id])?;
        }
        tx.execute_batch("RELEASE terminal_audit")?;
    }
    Ok(())
}

pub(super) fn cleanup_lock(
    board: &Board,
    c: &Change,
    legacy: Option<(&Path, &str)>,
) -> Result<Option<WorktreeLock>> {
    let pin = board
        .conn()
        .query_row(
            "SELECT pin FROM change_pins WHERE change_id=?",
            [&c.id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|s| serde_json::from_str::<Pin>(&s))
        .transpose()?;
    let key = pin.as_ref().map(Pin::resource);
    if key.is_none() && legacy.is_none() {
        anyhow::bail!("missing worktree pin")
    }
    WorktreeLock::writer(
        board.path().parent().context("missing state directory")?,
        key.as_deref(),
        legacy,
        crate::worktree_lock::FORK_WINDOW_GRACE,
    )
}

pub(super) fn check_removal(
    board: &Board,
    c: &Change,
    root: &Path,
    opts: git::BoundedGit<'_>,
) -> Result<()> {
    ensure!(
        git::bounded::common_dir_bounded(root, opts)? == Path::new(&c.repository_id),
        "repository binding changed"
    );
    let db = board.conn();
    let stored = crate::board::changes::by_id(db, &c.id)?;
    ensure!(
        stored.owns_worktree
            && stored.worktree_path == c.worktree_path
            && stored.branch == c.branch
            && stored.repository_id == c.repository_id
            && matches!(stored.landing_state.as_str(), "merged" | "aborted"),
        "cleanup binding changed"
    );
    ensure!(!unresolved(db, c)?, "branch has live consumers");
    let path = Path::new(&c.worktree_path);
    if path.try_exists()? {
        let pin = Pin::resolve(path)?;
        ensure!(
            db.prepare("SELECT 1 FROM change_pins WHERE change_id=? AND pin=?")?
                .exists(params![c.id, serde_json::to_string(&pin)?])?,
            "replaced worktree"
        );
    }
    c.check_cleanup(root, opts)
}

#[cfg(all(test, unix))]
#[test]
fn cleanup_lock_waits_for_fork_window_before_deferring() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let mut board = Board::open_and_init(&root.join("board.db"))?;
    let build = board.create_build(
        "pair",
        None,
        "main",
        "ab/pair",
        root.to_str().unwrap(),
        None,
        10,
    )?;
    let change = board.single_change(&build.id)?;
    let legacy = Some((root, "pair"));

    // Keep the shared slug locked through the entire grace to avoid racing a timed release.
    let held = WorktreeLock::try_acquire(root, "pair")?.unwrap();
    let start = std::time::Instant::now();
    assert!(cleanup_lock(&board, &change, legacy)?.is_none());
    assert!(start.elapsed() >= crate::worktree_lock::FORK_WINDOW_GRACE);
    drop(held);
    assert!(cleanup_lock(&board, &change, legacy)?.is_some());
    Ok(())
}
