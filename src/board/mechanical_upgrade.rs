//! Ticketless PR reservations. Every transition includes its message and wake in the same CAS.
use super::{Board, PostOptions, forge::Guarded, lifecycle::supervisor_guard_tx, now_rfc3339};
use anyhow::Result;
use rusqlite::params;
use serde::Serialize;

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct MechanicalUpgradePr {
    pub id: i64,
    #[serde(skip)]
    pub binding: String,
    pub branch: String,
    pub target_branch: String,
    pub base_sha: String,
    pub head_sha: String,
    pub kind: String,
    pub version: String,
    pub fingerprint: String,
    pub auto_merged_skills: Vec<String>,
    pub pm: Option<String>,
    pub package_dir_rel: Option<std::path::PathBuf>,
    pub pr_number: Option<u64>,
    pub pr_url: Option<String>,
    pub status: String,
    pub revision: i64,
    pub requested: bool,
    pub notified: bool,
    pub fyi: bool,
    pub sync_status: Option<String>,
}

pub(crate) enum Notice {
    Quiet(String),
    General(String),
    Intake(String),
}

impl Board {
    pub fn list_open_mechanical_upgrade_prs(&self) -> Result<Vec<MechanicalUpgradePr>> {
        self.mechanical_rows("status='open'")
    }
    pub(crate) fn pending_upgrades(&self) -> Result<Vec<MechanicalUpgradePr>> {
        self.mechanical_rows("status IN ('opening','open') OR sync_status='pending'")
    }
    fn mechanical_rows(&self, condition: &str) -> Result<Vec<MechanicalUpgradePr>> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT id, binding, branch, target_branch, base_sha, head_sha, kind, version,
                    fingerprint, auto_merged_skills_json, pm, package_dir_rel, pr_number, pr_url,
                    status, revision, auto_merge_requested_at IS NOT NULL,
                    human_notified_at IS NOT NULL, fyi_notified_at IS NOT NULL, sync_status
             FROM mechanical_upgrade_prs WHERE {condition} ORDER BY id"
        ))?;
        let mut rows = stmt.query([])?;
        let mut result = vec![];
        while let Some(r) = rows.next()? {
            result.push(MechanicalUpgradePr {
                id: r.get(0)?,
                binding: r.get(1)?,
                branch: r.get(2)?,
                target_branch: r.get(3)?,
                base_sha: r.get(4)?,
                head_sha: r.get(5)?,
                kind: r.get(6)?,
                version: r.get(7)?,
                fingerprint: r.get(8)?,
                auto_merged_skills: serde_json::from_str(&r.get::<_, String>(9)?)?,
                pm: r.get(10)?,
                package_dir_rel: r.get::<_, Option<String>>(11)?.map(Into::into),
                pr_number: r.get(12)?,
                pr_url: r.get(13)?,
                status: r.get(14)?,
                revision: r.get(15)?,
                requested: r.get(16)?,
                notified: r.get(17)?,
                fyi: r.get(18)?,
                sync_status: r.get(19)?,
            });
        }
        Ok(result)
    }

    pub(crate) fn upgrade_guard(
        &mut self,
        holder: Option<&str>,
        direct: Option<&MechanicalUpgradePr>,
    ) -> Result<bool> {
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, holder)? {
            return Ok(false);
        }
        if let Some(p) = direct {
            return Ok(tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM mechanical_upgrade_prs
                               WHERE id=? AND revision=? AND head_sha=? AND status='open')
                 AND NOT EXISTS(SELECT 1 FROM builds WHERE status='ready_to_merge')",
                params![p.id, p.revision, p.head_sha],
                |r| r.get(0),
            )?);
        }
        Ok(true)
    }

    pub(crate) fn reserve_upgrade(
        &mut self,
        holder: Option<&str>,
        p: &MechanicalUpgradePr,
    ) -> Result<Guarded<i64>> {
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, holder)? {
            return Ok(Guarded::Fenced);
        }
        let now = now_rfc3339();
        tx.execute(
            "INSERT INTO mechanical_upgrade_prs(
                binding, branch, target_branch, base_sha, head_sha, kind, version, fingerprint,
                auto_merged_skills_json, pm, package_dir_rel, status, created_at, updated_at
             ) VALUES(?,?,?,?,?,?,?,?,?,?,?,'opening',?,?)",
            params![
                p.binding,
                p.branch,
                p.target_branch,
                p.base_sha,
                p.head_sha,
                p.kind,
                p.version,
                p.fingerprint,
                serde_json::to_string(&p.auto_merged_skills)?,
                p.pm,
                p.package_dir_rel.as_ref().map(|d| d.to_string_lossy()),
                now,
                now
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(Guarded::Done(id))
    }

    pub(crate) fn advance_upgrade(
        &mut self,
        holder: Option<&str>,
        from: &str,
        p: &MechanicalUpgradePr,
        notice: Option<Notice>,
    ) -> Result<Guarded<()>> {
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, holder)? {
            return Ok(Guarded::Fenced);
        }
        let now = now_rfc3339();
        let changed=tx.execute("UPDATE mechanical_upgrade_prs SET revision=revision+1,updated_at=?1,status=?2,pr_number=?3,pr_url=?4,sync_status=?5,
            auto_merge_requested_at=coalesce(auto_merge_requested_at,CASE WHEN ?6 THEN ?1 END),
            human_notified_at=coalesce(human_notified_at,CASE WHEN ?7 THEN ?1 END),
            fyi_notified_at=coalesce(fyi_notified_at,CASE WHEN ?8 THEN ?1 END),
            escalated_at=coalesce(escalated_at,CASE WHEN ?2='escalated' THEN ?1 END)
            WHERE id=?9 AND revision=?10 AND head_sha=?11 AND status=?12",
            params![now,p.status,p.pr_number,p.pr_url,p.sync_status,p.requested,p.notified,p.fyi,p.id,p.revision,p.head_sha,from])?;
        if changed != 1 {
            return Ok(Guarded::Fenced);
        }
        let message = if let Some(n) = notice {
            Some(post(&tx, n, &now)?)
        } else {
            None
        };
        if from == "opening" && p.kind == "skills_only" {
            record(&tx, &p.fingerprint, &p.version, &now, message)?;
        }
        tx.commit()?;
        Ok(Guarded::Done(()))
    }

    pub(crate) fn record_landing(
        &mut self,
        holder: Option<&str>,
        key: &str,
        version: &str,
        notice: Option<Notice>,
    ) -> Result<Guarded<()>> {
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, holder)? {
            return Ok(Guarded::Fenced);
        }
        let now = now_rfc3339();
        if record(&tx, key, version, &now, None)?
            && let Some(n) = notice
        {
            let id = post(&tx, n, &now)?;
            tx.execute(
                "UPDATE skill_upgrade_notices SET message_id=? WHERE fingerprint=?",
                params![id, key],
            )?;
        }
        tx.commit()?;
        Ok(Guarded::Done(()))
    }
}
fn record(
    tx: &rusqlite::Transaction,
    key: &str,
    version: &str,
    now: &str,
    msg: Option<i64>,
) -> Result<bool> {
    Ok(tx.execute("INSERT OR IGNORE INTO skill_upgrade_notices(fingerprint,version,posted_at,message_id) VALUES(?,?,?,?)",params![key,version,now,msg])?==1)
}
fn post(tx: &rusqlite::Transaction, n: Notice, now: &str) -> Result<i64> {
    let (channel, body, quiet) = match n {
        Notice::Quiet(b) => ("general", b, true),
        Notice::General(b) => ("general", b, false),
        Notice::Intake(b) => ("intake", b, false),
    };
    Board::post_message_with_options_tx(
        tx,
        channel,
        None,
        "system",
        &body,
        &[],
        PostOptions {
            suppress_mentions: true,
            suppress_director_wake: quiet,
            director_wake_reason: (!quiet).then_some("skill_upgrade"),
            ..Default::default()
        },
        now,
    )
}

impl Board {
    /// Serialize a local fast-forward with ordinary build merges. The supervisor lease is
    /// only checked, never acquired here. A fenced owner's short target lease expires.
    pub(crate) fn upgrade_target(
        &mut self,
        holder: Option<&str>,
        resource: &str,
        owner: &str,
        acquire: bool,
    ) -> Result<Guarded<bool>> {
        anyhow::ensure!(resource.starts_with("merge:"), "expected a merge resource");
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, holder)? {
            return Ok(Guarded::Fenced);
        }
        let changed = if acquire {
            let now = chrono::Utc::now();
            tx.execute("INSERT INTO leases(resource,holder,acquired_at,expires_at) VALUES(?,?,?,?)
                ON CONFLICT(resource) DO UPDATE SET holder=excluded.holder,acquired_at=excluded.acquired_at,expires_at=excluded.expires_at
                WHERE leases.expires_at<=excluded.acquired_at AND leases.holder NOT LIKE 'orphan-hold:%'",
                params![resource,owner,now.to_rfc3339(),(now+chrono::Duration::minutes(15)).to_rfc3339()])?
        } else {
            tx.execute(
                "DELETE FROM leases WHERE resource=? AND holder=?",
                params![resource, owner],
            )?
        };
        tx.commit()?;
        Ok(Guarded::Done(changed == 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn migration_reservation_fencing_and_atomic_notifications() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("board.db");
        let b = Board::open_and_init(&path).unwrap();
        b.conn()
            .execute_batch("DROP TABLE mechanical_upgrade_prs")
            .unwrap();
        drop(b);
        let mut b = Board::open_and_init(&path).unwrap();
        b.conn().execute_batch("INSERT INTO leases(resource,holder,expires_at,acquired_at) VALUES('supervisor','new','9999-01-01T00:00:00Z','2026-01-01T00:00:00Z')").unwrap();
        let mut p = MechanicalUpgradePr {
            kind: "skills_only".into(),
            head_sha: "abc".into(),
            branch: "ab/upgrade-skills-1".into(),
            ..Default::default()
        };
        assert!(matches!(
            b.reserve_upgrade(Some("old"), &p).unwrap(),
            Guarded::Fenced
        ));
        let Guarded::Done(id) = b.reserve_upgrade(None, &p).unwrap() else {
            panic!()
        };
        p.id = id;
        assert!(b.reserve_upgrade(None, &p).is_err());
        assert!(b.list_open_mechanical_upgrade_prs().unwrap().is_empty());
        assert_eq!(b.pending_upgrades().unwrap().len(), 1);
        p.status = "open".into();
        assert!(b.advance_upgrade(None, "opening", &p, None).is_err());
        p.status = "escalated".into();
        let post = || Some(Notice::Intake("review".into()));
        for (holder, head, from) in [
            ("old", "abc", "opening"),
            ("new", "zzz", "opening"),
            ("new", "abc", "open"),
        ] {
            p.head_sha = head.into();
            assert!(matches!(
                b.advance_upgrade(Some(holder), from, &p, post()).unwrap(),
                Guarded::Fenced
            ));
        }
        assert!(b.list_pending_wakes(Some("director")).unwrap().is_empty());
        assert!(matches!(
            b.advance_upgrade(Some("new"), "opening", &p, post())
                .unwrap(),
            Guarded::Done(())
        ));
        assert!(matches!(
            b.advance_upgrade(None, "opening", &p, post()).unwrap(),
            Guarded::Fenced
        ));
        assert_eq!(b.list_pending_wakes(Some("director")).unwrap().len(), 1);
        assert!(b.pending_upgrades().unwrap().is_empty());
        assert!(b.owns_supervisor_lease("new").unwrap());
    }
}
