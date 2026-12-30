//! One durable terminal decision per Build, independent of change journals.
use super::{AbortBuildStats, Board, Build, Ticket, now_rfc3339, queries::row_to_build};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, Transaction, params};

pub(super) fn finish_ticket(
    tx: &Transaction<'_>,
    build: &Build,
    tid: &str,
    now: &str,
) -> Result<Vec<Ticket>> {
    tx.execute(
        "UPDATE tickets
                 SET status = 'done',
                     updated_at = CASE WHEN source = 'local' THEN ?2 ELSE updated_at END
                 WHERE id = ?1",
        params![tid, now],
    )?;
    tx.execute(
        "DELETE FROM ticket_intake_announcements WHERE ticket_id = ?1",
        params![tid],
    )?;
    tx.execute(
        "DELETE FROM leases WHERE resource = ?1 AND holder=?2",
        params![format!("ticket:{tid}"), format!("build:{}", build.slug)],
    )?;
    Board::recompute_local_dependents_tx(tx, tid, now)
}

pub(super) fn check_landing(db: &Connection, b: &Build) -> Result<()> {
    ensure!(
        !db.prepare("SELECT 1 FROM leases WHERE expires_at>? AND (instr(holder,?)=1 OR holder=?)")?
            .exists(params![
                now_rfc3339(),
                format!("landing:{}:", b.id),
                format!("merge:{}", b.slug)
            ])?,
        "landing in progress"
    );
    Ok(())
}

pub(crate) fn unresolved(db: &Connection, c: &super::Change) -> Result<bool> {
    Ok(!c.consumers(db)?.is_empty() || db.prepare(
        "SELECT 1 FROM build_finalizations WHERE parent_change_id=?1 AND completed_at IS NULL
         UNION ALL SELECT 1 FROM change_intents WHERE repository_id=?2 AND json_extract(request,'$.target_branch')=?3
         UNION ALL SELECT 1 FROM start_intents WHERE repository_id=?2 AND json_extract(request,'$.target')=?3")?
        .exists(params![c.id,c.repository_id,c.branch])?)
}

pub(super) fn record(
    tx: &Transaction<'_>,
    stats: &AbortBuildStats,
    actor: &str,
    summary: Option<&str>,
    owed: &[String],
) -> Result<()> {
    let b = &stats.build;
    let action = if (b.status == "merged" || stats.ticket_reset)
        && tx
            .prepare("SELECT 1 FROM tickets WHERE id=? AND source!='local'")?
            .exists([&b.ticket_id])?
    {
        Some(if stats.ticket_reset { "ready" } else { "done" })
    } else {
        None
    };
    let state = |needed| if needed { "pending" } else { "not_applicable" };
    tx.execute(
        "INSERT INTO build_terminals(build_id,outcome,actor,summary,stats,ticket_action,
         ticket_state,owed_intake_json,intake_state) VALUES(?,?,?,?,?,?,?,?,?)",
        params![
            b.id,
            b.status,
            actor,
            summary,
            serde_json::to_string(stats)?,
            action,
            state(action.is_some()),
            serde_json::to_string(owed)?,
            state(!owed.is_empty())
        ],
    )?;
    tx.execute(
        "INSERT INTO terminal_cleanup(build_id,change_id)
         SELECT build_id,id FROM changes WHERE build_id=?",
        [&b.id],
    )?;
    Ok(())
}

impl Board {
    pub(crate) fn commit_completion(
        &mut self,
        before: &Build,
        actor: &str,
        summary: &str,
    ) -> Result<()> {
        let tx = self.write_tx()?;
        let b = tx.query_row(
            "SELECT * FROM build_compat WHERE id=?",
            [&before.id],
            row_to_build,
        )?;
        ensure!(
            b.project_lead_instance_id == before.project_lead_instance_id,
            "changed Build owner"
        );
        ensure!(b.status != "aborted", "build is aborted");
        if b.status == "merged" {
            return Ok(());
        }
        ensure!(
            b.completion_mode == "explicit" || b.change_count > 1,
            "automatic single change requires landing"
        );
        super::coordination::no_pending(&tx, &b.id)?;
        check_landing(&tx, &b)?;
        for id in tx
            .prepare("SELECT id FROM changes WHERE build_id=?")?
            .query_map([&b.id], |r| r.get::<_, String>(0))?
        {
            let c = super::changes::by_id(&tx, &id?)?;
            ensure!(c.landing_state == "merged", "unresolved change {}", c.name);
            let j = Self::journal_for(&tx, &c.id)?.context("missing landing journal")?;
            ensure!(
                j.is_complete()
                    && super::finalize::FinalizeStep::ALL
                        .into_iter()
                        .all(|s| j.step_terminal(s))
                    && !unresolved(&tx, &c)?,
                "unresolved integration delivery for {}",
                c.name
            );
        }
        let now = now_rfc3339();
        let drained =
            Self::drain_build_work_tx(&tx, &b.id, &b.slug, "cancelled: build merged", &now)?;
        let changed=tx.execute(
            "UPDATE builds SET status='merged',stage='merged',summary=?,blocked_reason=NULL,updated_at=?
             WHERE id=? AND status NOT IN ('merged','aborted')",
            params![summary,now,b.id],
        )?;
        ensure!(changed == 1, "build changed");
        let mut owed = Vec::new();
        let mut lease_released = false;
        if let Some(tid) = &b.ticket_id {
            lease_released = tx
                .prepare("SELECT 1 FROM leases WHERE resource=? AND holder=?")?
                .exists(params![
                    format!("ticket:{tid}"),
                    format!("build:{}", b.slug)
                ])?;
            owed = finish_ticket(&tx, &b, tid, &now)?
                .into_iter()
                .map(|t| t.id)
                .collect();
        }
        let build = tx.query_row(
            "SELECT * FROM build_compat WHERE id=?",
            [&b.id],
            row_to_build,
        )?;
        record(
            &tx,
            &AbortBuildStats {
                build,
                cancelled_jobs: drained.jobs,
                cancelled_wakes: drained.wakes,
                cancelled_timers: drained.timers,
                lease_released,
                ticket_reset: false,
                warnings: vec![],
            },
            actor,
            Some(summary),
            &owed,
        )?;
        tx.commit()?;
        Ok(())
    }
}
