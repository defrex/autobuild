//! Specialist selection is resolved once. A retry reuses both pins even if
//! another change has since been added to the Build.
use super::{Board, Build, Change, assignments::Pin, changes, instances, queries};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;

pub struct JobTarget {
    pub instance: instances::Instance,
    pub build: Build,
    pub change: Option<Change>,
    pub resource: Option<String>,
    pub(crate) home: Option<Pin>,
}

impl JobTarget {
    pub(crate) fn write_lease_key(&self) -> String {
        self.resource
            .clone()
            .unwrap_or_else(|| format!("worktree-write:{}", self.build.slug))
    }
}

impl Board {
    pub(crate) fn latest_selected_job(
        &self,
        build: &str,
        role: &str,
        change: Option<&str>,
    ) -> Result<Option<super::SpecialistJob>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT * FROM specialist_jobs WHERE build_id=? AND role=? AND change_id IS ?
             ORDER BY created_at DESC,rowid DESC LIMIT 1",
                params![build, role, change],
                queries::row_to_specialist_job,
            )
            .optional()?)
    }
    pub fn job_target(&self, id: &str) -> Result<JobTarget> {
        let job = self.get_specialist_job(id)?.context("unknown job")?;
        let db = self.conn();
        let instance = instances::lookup(db, &job.instance_id)?.context("missing specialist")?;
        ensure!(
            instance.kind == "specialist"
                && instance.role == job.role
                && instance.build_id.as_ref() == Some(&job.build_id),
            "invalid specialist binding"
        );
        let build = db.query_row(
            "SELECT * FROM build_compat WHERE id=?",
            [&job.build_id],
            queries::row_to_build,
        )?;
        let change = job
            .change_id
            .map(|id| {
                db.query_row(
                    "SELECT * FROM changes WHERE id=? AND build_id=?",
                    params![id, build.id],
                    changes::row,
                )
            })
            .transpose()?;
        let home = Pin::read(db, &instance.id)?;
        let resource = db
            .query_row(
                "SELECT resource FROM specialist_targets WHERE instance_id=?",
                [&instance.id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(JobTarget {
            instance,
            build,
            change,
            resource,
            home,
        })
    }
}

pub(super) fn migrate(db: &Connection) -> Result<()> {
    if !Board::table_columns(db, "wakes")?.contains("specialist_job_id") {
        db.execute_batch(
            "ALTER TABLE wakes ADD COLUMN specialist_job_id TEXT REFERENCES specialist_jobs(id);",
        )?;
    }
    db.execute_batch("CREATE UNIQUE INDEX IF NOT EXISTS wake_specialist ON wakes(specialist_job_id) WHERE specialist_job_id IS NOT NULL;")?;
    let migrated = Board::table_columns(db, "specialist_jobs")?.contains("launch_home")
        && db
            .prepare("SELECT 1 FROM sqlite_schema WHERE name='specialist_migration_fence'")?
            .exists([])?;
    // Refresh the writer version without replaying specialist assignment backfill.
    db.execute_batch(
        "DROP TRIGGER IF EXISTS specialist_migration_fence;
         CREATE TRIGGER specialist_migration_fence BEFORE INSERT ON build_channels
         BEGIN SELECT ab_change_writer_v6(); END;",
    )?;
    if migrated {
        return Ok(());
    }
    if !Board::table_columns(db, "specialist_jobs")?.contains("change_id") {
        db.execute_batch(
            "ALTER TABLE specialist_jobs ADD COLUMN change_id TEXT REFERENCES changes(id);
 ALTER TABLE specialist_jobs ADD COLUMN launch_home TEXT;",
        )?;
    }
    db.execute_batch("UPDATE specialist_jobs AS j SET change_id=(SELECT min(c.id) FROM changes c JOIN instances i ON i.id=j.instance_id
 LEFT JOIN change_origins o ON o.change_id=c.id
 WHERE c.build_id=j.build_id AND i.home IN (c.worktree_path,o.physical_path) HAVING count(*)=1)
 WHERE change_id IS NULL;")?;
    // Retries already share a root instance. Pin each surviving directory
    // once and leave deleted history alone.
    let rows = db
        .prepare(
            "SELECT DISTINCT j.instance_id,i.home,j.change_id,c.worktree_path
         FROM specialist_jobs j JOIN instances i ON i.id=j.instance_id
         LEFT JOIN changes c ON c.id=j.change_id
         JOIN builds b ON b.id=j.build_id
         WHERE j.status IN ('queued','running') OR
            (j.status='interrupted' AND b.status NOT IN ('merged','aborted'))",
        )?
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, home, change, path) in rows {
        if let Ok(pin) = Pin::resolve(Path::new(&home)) {
            if Pin::read(db, &id)?.is_none() {
                pin.insert(db, &id)?;
            }
            if let (Some(c), Some(path)) = (change, path)
                && !db
                    .prepare("SELECT 1 FROM specialist_targets WHERE instance_id=?")?
                    .exists([&id])?
            {
                pin_target(db, &id, &c, &Pin::resolve(Path::new(&path))?)?;
            }
        }
    }
    ensure!(!db.prepare("SELECT 1 FROM specialist_jobs WHERE status IN ('queued','running') AND write_access AND change_id IS NULL")?.exists([])?,"ambiguous live writer");
    if super::read_identity(db)?.is_some() {
        ensure!(!db.prepare("SELECT 1 FROM specialist_jobs j WHERE status IN ('running','queued') AND write_access AND NOT EXISTS(SELECT 1 FROM specialist_targets s WHERE s.instance_id=j.instance_id)")?.exists([])?,"unresolved live writer worktree");
    }
    db.execute_batch("INSERT OR IGNORE INTO turn_bindings(turn_id,home,requested,dev,ino,initial,grants)
 SELECT j.turn_id,p.home,p.requested,p.dev,p.ino,0,p.grants FROM specialist_jobs j JOIN instance_home_pins p USING(instance_id) WHERE j.status='running' AND j.turn_id IS NOT NULL;")?;
    Ok(())
}

pub(super) fn pin_target(db: &Connection, id: &str, change: &str, pin: &Pin) -> Result<()> {
    ensure!(
        db.prepare("SELECT 1 FROM change_origins WHERE change_id=? AND physical_path=?")?
            .exists(params![change, pin.home])?,
        "selected worktree redirected"
    );
    db.execute(
        "INSERT INTO specialist_targets(instance_id,change_id,pin,resource) VALUES(?,?,?,?)",
        params![id, change, serde_json::to_string(pin)?, pin.resource()],
    )?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Phase {
    Launch,
    Running,
}

pub(crate) fn check_target(db: &Connection, id: &str, phase: Phase) -> Result<()> {
    let Some((json, c)) = db
        .query_row(
            "SELECT s.pin,c.* FROM specialist_targets s JOIN changes c ON s.change_id=c.id
         WHERE s.instance_id=?",
            [id],
            |r| Ok((r.get::<_, String>(0)?, changes::row(r)?)),
        )
        .optional()?
    else {
        return Ok(());
    };
    let pin: Pin = serde_json::from_str(&json)?;
    pin.check()?;
    let path = Path::new(&c.worktree_path);
    let identity = super::read_identity(db)?;
    if identity.is_some() || path.join(".git").exists() {
        let repo = changes::registered(path)?;
        if let Some(identity) = identity {
            ensure!(
                identity.checkouts.values().any(|r| r == &repo),
                "checkout no longer bound"
            );
        }
        ensure!(
            repo.main_root == Path::new(&c.checkout_path)
                && repo.common_dir == Path::new(&c.repository_id)
                && (phase == Phase::Running || crate::git::current_branch(path)? == c.branch),
            "checkout or branch changed for {}",
            c.name
        );
    }
    Ok(())
}

#[derive(Default)]
pub struct Selection<'a> {
    pub name: Option<&'a str>,
    pub dir: Option<&'a Path>,
    pub grants: Option<&'a [String]>,
    // Check the service preview under the same lock as insertion.
    pub expected: Option<Option<&'a str>>,
}

pub(crate) fn select(db: &Connection, build: &str, name: Option<&str>) -> Result<Option<Change>> {
    if let Some(name) = name {
        return Ok(Some(
            db.query_row(
                "SELECT * FROM changes WHERE build_id=? AND name=?",
                params![build, name],
                changes::row,
            )
            .optional()?
            .context("unknown change in Build")?,
        ));
    }
    Ok(db.query_row("SELECT * FROM changes WHERE build_id=?1 AND (SELECT count(*) FROM changes WHERE build_id=?1)=1",[build],changes::row).optional()?)
}

pub(crate) fn check_pins(db: &Connection, id: &str, phase: Phase) -> Result<()> {
    if super::read_identity(db)?.is_some() {
        ensure!(Pin::read(db,id)?.is_some() && !db.prepare("SELECT 1 FROM specialist_jobs j WHERE instance_id=? AND change_id IS NOT NULL AND NOT EXISTS(SELECT 1 FROM specialist_targets s WHERE s.instance_id=j.instance_id AND s.change_id=j.change_id)")?.exists([id])?,"missing specialist pin");
    }
    super::assignments::check_home(db, id)?;
    check_target(db, id, phase)
}

pub(super) fn writer_keys(db: &Connection, job: &str, slug: &str) -> Result<Vec<String>> {
    let mut keys = Vec::new();
    let (resource, count): (Option<String>, i64) = db.query_row(
        "SELECT s.resource,b.change_count FROM specialist_jobs j
         JOIN build_compat b ON j.build_id=b.id
         LEFT JOIN specialist_targets s ON s.instance_id=j.instance_id WHERE j.id=?",
        [job],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if let Some(key) = resource {
        keys.push(key)
    }
    if count == 1 {
        keys.push(format!("worktree-write:{slug}"));
    }
    ensure!(!keys.is_empty(), "missing physical resource");
    Ok(keys)
}

pub(crate) fn busy(db: &Connection, key: &str) -> Result<bool> {
    Ok(db.prepare("SELECT 1 FROM specialist_jobs j JOIN turn_runs t ON j.turn_id=t.id JOIN builds b ON b.id=j.build_id LEFT JOIN specialist_targets s ON j.instance_id=s.instance_id
 WHERE j.write_access AND t.ended_at IS NULL AND (s.resource=?1 OR 'worktree-write:'||b.slug=?1)")?.exists([key])?)
}
