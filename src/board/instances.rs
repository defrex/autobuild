//! Durable actor bindings. Only provisioning and upgrade create names.
//! Canonical IDs are immutable, including when another spelling is added.
use super::{Board, Lease};
use anyhow::{Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, functions::FunctionFlags, params};
use std::path::Path;

pub type InstanceId = String;
#[derive(Debug, Clone)]
pub struct Instance {
    pub id: InstanceId,
    pub kind: String,
    pub role: String,
    pub address: String,
    pub home: String,
    pub lifecycle: String,
    pub build_id: Option<String>,
    pub assignment_id: Option<String>,
}

pub fn lookup(db: &Connection, name: &str) -> Result<Option<Instance>> {
    if matches!(name, "user" | "system")
        || name.starts_with("schedule:")
        || super::is_external_agent_actor(name)
    {
        return Ok(None);
    }
    Ok(db
        .prepare_cached(
            "SELECT i.id,kind,role,address,home,lifecycle,build_id,assignment_id
 FROM instance_names n JOIN instances i ON i.id=n.instance_id WHERE n.name=?",
        )?
        .query_row([name], |r| {
            Ok(Instance {
                id: r.get(0)?,
                kind: r.get(1)?,
                role: r.get(2)?,
                address: r.get(3)?,
                home: r.get(4)?,
                lifecycle: r.get(5)?,
                build_id: r.get(6)?,
                assignment_id: r.get(7)?,
            })
        })
        .optional()?)
}

pub fn canonical(db: &Connection, name: &str) -> Result<String> {
    Ok(lookup(db, name)?.map_or_else(|| name.to_owned(), |i| i.id))
}

pub fn lease_key(db: &Connection, resource: &str) -> Result<String> {
    if let Some((name, suffix @ ("interactive" | "fallback-hold"))) = resource.rsplit_once(':')
        && let Some(i) = lookup(db, name)?
        && i.kind == "director"
    {
        return Ok(format!("{}:{suffix}", i.id));
    }
    match resource.strip_prefix("turn:") {
        Some(name) => Ok(format!("turn:{}", canonical(db, name)?)),
        None => Ok(resource.into()),
    }
}
/// Only explicit names are routable. Offer choices without creating a bare instance.
pub fn recipient(db: &Connection, name: &str) -> Result<String> {
    let name = name.trim_start_matches('@');
    if let Some(i) = lookup(db, name)? {
        return Ok(i.id);
    }
    let mut query = db.prepare(
        "SELECT address FROM instances WHERE role=? AND lifecycle='active' ORDER BY address",
    )?;
    let choices = query
        .query_map([name], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(
        choices.is_empty(),
        "unknown instance or ambiguous role `{name}`; select an address: {}",
        choices.join(", ")
    );
    Ok(name.into())
}
pub fn delivery(db: &Connection, name: &str) -> Result<String> {
    if super::is_external_agent_actor(name) || name == "user" {
        return Ok(name.into());
    }
    let Some(i) = lookup(db, &recipient(db, name)?)? else {
        bail!("unknown instance `{name}`")
    };
    ensure!(
        i.lifecycle == "active"
            && !super::assignments::closing(db, &i.id)?
            && !matches!(i.kind.as_str(), "specialist" | "legacy"),
        "inactive or job-only instance `{name}`"
    );
    Ok(i.id)
}

pub(super) fn valid_qualifier(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

impl Board {
    pub fn project_leads(&self) -> Result<Vec<String>> {
        let mut stmt=self.conn().prepare("SELECT address FROM instances WHERE kind='director' AND is_default AND lifecycle='active' ORDER BY address")?;
        Ok(stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub fn instance(&self, name: &str) -> Result<Option<Instance>> {
        lookup(self.conn(), name)
    }
    pub fn intake_instance(&self) -> Result<Option<Instance>> {
        let id: Option<String> =
            self.conn()
                .query_row("SELECT intake FROM board_routing", [], |r| r.get(0))?;
        match id {
            Some(id) => self.instance(&id),
            None => Ok(None),
        }
    }
    pub(crate) fn is_intake(&self, id: &str) -> Result<bool> {
        Ok(self
            .conn()
            .query_row("SELECT intake IS ? FROM board_routing", [id], |r| r.get(0))?)
    }

    /// Resolve aliases before selecting channel context, including for
    /// read-only inspection of a temporarily disabled role.
    pub fn responder_channels<'a>(
        &self,
        config: &'a crate::config::Config,
        id: &str,
    ) -> Result<Vec<&'a str>> {
        let mut channels = Vec::new();
        if self.is_intake(id)? {
            channels.extend(["general", "intake"]);
        }
        for (channel, c) in &config.channels {
            if c.enabled
                && let Some(peer) = c.responder.as_deref()
                && canonical(self.conn(), peer)? == id
            {
                channels.push(channel.as_str());
            }
        }
        Ok(channels)
    }

    #[cfg(test)]
    pub(crate) fn seed_reactive(&self, name: &str) {
        self.conn()
            .execute(
                "INSERT INTO instances(id,role,address,kind,lifecycle,home,is_default)
        VALUES(?1,?1,?1,'reactive','active','/tmp',1)",
                [name],
            )
            .unwrap();
    }

    /// Reserve an additional qualified spelling for the same instance.
    /// The original name and all existing turn/lease keys stay valid.
    pub fn add_instance_alias(&mut self, id: &str, alias: &str) -> Result<()> {
        let tx = self.write_tx()?;
        let owner = lookup(&tx, id)?.ok_or_else(|| anyhow::anyhow!("unknown instance {id}"))?;
        ensure!(
            owner.kind == "reactive"
                && owner.lifecycle == "active"
                && alias
                    .split_once(':')
                    .is_some_and(|(role, q)| role == owner.role && valid_qualifier(q)),
            "invalid instance alias"
        );
        tx.execute(
            "INSERT INTO instance_names(name,instance_id) VALUES(?1,?2)",
            params![alias, owner.id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Trusted provisioning for an existing reactive role. No message path calls this.
    pub fn create_reactive_instance(
        &mut self,
        role: &str,
        qualifier: &str,
        home: &Path,
    ) -> Result<InstanceId> {
        ensure!(
            home.is_absolute() && valid_qualifier(qualifier),
            "invalid instance binding"
        );
        let id = format!("{role}:{qualifier}");
        let tx = self.write_tx()?;
        ensure!(tx.execute("INSERT INTO instances(id,kind,role,address,home,lifecycle,assignment_id)
 SELECT ?1,'reactive',role,?1,?2,'active',?1 FROM instances WHERE role=?3 AND is_default AND kind='reactive' AND lifecycle='active'",params![id,home.to_string_lossy(),role])?==1,"unknown reactive role");
        tx.commit()?;
        Ok(id)
    }

    // Reactive profile homes and assignment lifecycles belong to sync_profile.
    pub(super) fn sync_defaults(
        tx: &Connection,
        roster: &crate::config::roster::ResolvedRoster,
        profile: bool,
    ) -> Result<()> {
        use crate::config::roster::Kind;

        let mut enabled = Vec::new();
        for (name, r) in roster.iter().filter(|(_, r)| r.has_bare_instance()) {
            let name = if !profile && roster.migrated.as_deref() == Some(name) {
                "director"
            } else {
                name
            };
            let kind = match r.kind {
                Kind::ProjectLead => "director",
                Kind::Reactive if !profile => "reactive",
                _ => continue,
            };
            let home = r.home.as_ref().unwrap().to_string_lossy();
            if let Some(i) = lookup(tx, name)? {
                ensure!(
                    tx.prepare("SELECT 1 FROM instances WHERE id=? AND is_default")?
                        .exists([&i.id])?
                        && i.kind == kind
                        && i.role == name
                        && i.lifecycle != "retired"
                        && (i.home.is_empty() || i.home == home),
                    "cannot rebind instance {name}"
                );
                tx.execute("UPDATE instances SET home=?2,lifecycle='active' WHERE id=?1 AND is_default AND (home='' OR lifecycle!='active')",params![i.id,home])?;
            } else {
                tx.execute("INSERT INTO instances(id,kind,role,address,home,lifecycle,is_default) VALUES(?1,?2,?1,?1,?3,'active',1)",params![name,kind,home])?;
            }
            enabled.push(name);
        }
        tx.execute("UPDATE instances SET lifecycle='disabled' WHERE is_default AND lifecycle='active' AND (kind='director' OR (NOT ?2 AND kind='reactive')) AND role NOT IN (SELECT value FROM json_each(?1))",params![serde_json::to_string(&enabled)?,profile])?;
        Ok(())
    }

    pub fn sync_instances(&mut self, config: &crate::config::Config, root: &Path) -> Result<()> {
        super::director_migration::check(self.conn(), config)?;
        if let Some(roster) = &config.roster {
            let tx = self.write_tx()?;
            super::director_migration::check(&tx, config)?;
            Self::sync_defaults(&tx, roster, false)?;
            tx.execute("UPDATE board_routing SET explicit=1,intake=(SELECT id FROM instances WHERE role=?1 AND is_default AND lifecycle='active'),checkout=?2",params![config.intake_responder.as_deref().map(|n|config.stored_role(n)),root.to_string_lossy()])?;
            tx.commit()?;
            return Ok(());
        }
        let roles = config.enabled_reactive_names();
        let enabled = serde_json::to_string(&roles)?;
        // A single snapshot suffices on the common, already synchronized read path.
        let current: bool = self.conn().query_row(
            "WITH enabled(role) AS (SELECT value FROM json_each(?1))
             SELECT NOT EXISTS (SELECT 1 FROM board_routing WHERE checkout='') AND NOT EXISTS (
                SELECT 1 FROM enabled e WHERE NOT EXISTS (
                    SELECT 1 FROM instance_names n JOIN instances i ON i.id=n.instance_id
                    WHERE n.name=e.role AND i.kind='reactive' AND i.role=e.role))
             AND NOT EXISTS (SELECT 1 FROM instances
                 WHERE (kind='reactive' AND lifecycle!='retired'
                        AND (lifecycle='active') != (role IN enabled))
                    OR (home='' AND kind IN ('director','reactive','chat')))",
            [&enabled],
            |r| r.get(0),
        )?;
        if current {
            return Ok(());
        }
        let tx = self.write_tx()?;
        super::director_migration::check(&tx, config)?;
        Self::sync_legacy(&tx, config, root)?;
        tx.commit()?;
        Ok(())
    }
    pub(super) fn sync_legacy(
        tx: &Connection,
        config: &crate::config::Config,
        root: &Path,
    ) -> Result<()> {
        let roles = config.enabled_reactive_names();
        let enabled = serde_json::to_string(&roles)?;
        for role in &roles {
            if let Some(i) = lookup(tx, role)? {
                ensure!(
                    i.kind == "reactive" && i.role == *role,
                    "reserved instance name {role}"
                );
            } else {
                tx.execute("INSERT INTO instances(id,kind,role,address,home,lifecycle,is_default) VALUES(?1,'reactive',?1,?1,?2,'active',1)",params![role,root.to_string_lossy()])?;
            }
        }
        tx.execute(
            "WITH enabled AS (SELECT value FROM json_each(?1))
             UPDATE instances SET lifecycle=CASE WHEN role IN enabled THEN 'active' ELSE 'disabled' END
             WHERE kind='reactive' AND lifecycle!='retired'
               AND (lifecycle='active') != (role IN enabled)",
             [enabled])?;
        tx.execute(
            "UPDATE instances SET home=? WHERE home='' AND kind IN ('director','reactive','chat')",
            [root.to_string_lossy()],
        )?;
        tx.execute(
            "UPDATE board_routing SET checkout=?",
            [root.to_string_lossy()],
        )?;
        Ok(())
    }
}

pub(super) fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function(
        "ab_assignment_writer_v2",
        0,
        FunctionFlags::SQLITE_INNOCUOUS,
        |_| Ok(1),
    )?;
    db.create_scalar_function(
        "ab_assignment_writer",
        0,
        FunctionFlags::SQLITE_INNOCUOUS,
        |_| Ok(1),
    )?;
    db.create_scalar_function(
        "ab_instance_writer",
        0,
        FunctionFlags::SQLITE_INNOCUOUS,
        |_| Ok(1),
    )?;
    db.create_scalar_function(
        "ab_project_lead_writer_v2",
        0,
        FunctionFlags::SQLITE_INNOCUOUS,
        |_| Ok(1),
    )?;
    db.create_scalar_function(
        "ab_change_writer_v3",
        0,
        FunctionFlags::SQLITE_INNOCUOUS,
        |_| Ok(1),
    )?;
    db.create_scalar_function(
        "ab_change_writer_v4",
        0,
        FunctionFlags::SQLITE_INNOCUOUS,
        |_| Ok(1),
    )?;
    db.create_scalar_function(
        "ab_change_writer_v5",
        0,
        FunctionFlags::SQLITE_INNOCUOUS,
        |_| Ok(1),
    )?;
    db.create_scalar_function(
        "ab_change_writer_v6",
        0,
        FunctionFlags::SQLITE_INNOCUOUS,
        |_| Ok(1),
    )?;
    super::coordination::register(db, None)?;
    Ok(())
}
pub(super) fn check_owner(db: &Connection) -> Result<()> {
    if Board::table_columns(db, "leases")?.is_empty() {
        return Ok(());
    }
    if let Some(lease) = db
        .query_row(
            "SELECT resource,holder,expires_at,acquired_at FROM leases WHERE resource='supervisor'",
            [],
            |r| {
                Ok(Lease {
                    resource: r.get(0)?,
                    holder: r.get(1)?,
                    expires_at: r.get(2)?,
                    acquired_at: r.get(3)?,
                })
            },
        )
        .optional()?
    {
        ensure!(
            !crate::supervisor::lifecycle::supervisor_lease_live(&lease),
            "stop the legacy supervisor before upgrading Board instances"
        );
    }
    Ok(())
}

const BINDINGS: &[(&str, &str, &str)] = &[
    ("messages", "author", "author_instance_id"),
    ("channels", "peer", "peer_instance_id"),
    ("wakes", "target", "target_instance_id"),
    ("timers", "target", "target_instance_id"),
    ("turn_runs", "actor", "instance_id"),
];

pub(super) fn schema_current(db: &Connection) -> Result<bool> {
    for (table, columns) in [
        (
            "assignments",
            "id instance_id requester requester_instance_id build_id grants prompt channel thread initial_wake state completed_at result completion_turn",
        ),
        (
            "instance_home_pins",
            "instance_id requested home dev ino hold grants",
        ),
        (
            "turn_bindings",
            "turn_id home requested dev ino initial grants",
        ),
        ("actor_cursors", "actor_instance_id"),
    ] {
        let existing = Board::table_columns(db, table)?;
        if columns.split_whitespace().any(|c| !existing.contains(c)) {
            return Ok(false);
        }
    }
    let missing = db
        .prepare(
            "SELECT 1 FROM sqlite_schema t
         WHERE t.name='instance_chat'
            OR (t.type='table' AND t.name NOT LIKE 'sqlite_%' AND
               (SELECT count(*) FROM sqlite_schema g WHERE g.type='trigger'
                AND g.tbl_name=t.name AND g.name GLOB 'guard_*' AND g.sql LIKE '%ab_change_writer_v6()%')!=3)",
        )?
        .exists([])?;
    if missing {
        return Ok(false);
    }
    let mut trigger = db.prepare("SELECT 1 FROM sqlite_schema WHERE type='trigger' AND name=?")?;
    for &(table, _, _) in BINDINGS {
        if !trigger.exists([format!("bind_{table}")])? {
            return Ok(false);
        }
    }
    Ok(trigger.exists(["bind_reconcile_turn"])?)
}

pub(super) fn migrate(
    db: &Connection,
    seed: bool,
    missing_owner: bool,
    profile: bool,
) -> Result<()> {
    for (table, col) in BINDINGS.iter().map(|&(t, _, c)| (t, c)).chain([
        ("reconcile_requests", "instance_id"),
        ("builds", "lead_instance_id"),
        ("specialist_jobs", "instance_id"),
    ]) {
        if !Board::table_columns(db, table)?.contains(col) {
            db.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN {col} TEXT REFERENCES instances(id);"
            ))?;
        }
        let unique = if table == "channels" { "UNIQUE" } else { "" };
        db.execute_batch(&format!(
            "CREATE {unique} INDEX IF NOT EXISTS idx_{table}_instance ON {table}({col});"
        ))?;
    }
    if !Board::table_columns(db, "messages")?.contains("author_turn_id") {
        db.execute_batch(
            "ALTER TABLE messages ADD COLUMN author_turn_id TEXT REFERENCES turn_runs(id);",
        )?;
    }
    if seed {
        db.execute_batch(
            "INSERT INTO instances(id,kind,role,address,home,lifecycle,is_default)
 SELECT 'director','director','director','director','','active',1
 WHERE NOT EXISTS(SELECT 1 FROM instance_names WHERE name='director')
 AND NOT EXISTS(SELECT 1 FROM instances WHERE role='director' AND is_default);",
        )?;
    }
    if missing_owner && !Board::table_columns(db, "builds")?.contains("project_lead_instance_id") {
        db.execute_batch(
            "ALTER TABLE builds ADD COLUMN project_lead_instance_id TEXT REFERENCES instances(id)",
        )?;
    }
    let missing_dest = !Board::table_columns(db, "messages")?.contains("destination_instance_id");
    if missing_dest {
        db.execute_batch("ALTER TABLE messages ADD COLUMN destination_instance_id TEXT REFERENCES instances(id);")?;
    }
    if missing_owner || missing_dest {
        let original: Option<String> = db
            .query_row(
                "SELECT id FROM instances WHERE kind='director' AND role='director' AND is_default",
                [],
                |r| r.get(0),
            )
            .optional()?;
        ensure!(
            (original.is_some() || !db.prepare("SELECT 1 FROM builds")?.exists([])?)
             && !db.prepare("SELECT 1 FROM instance_names WHERE name='director' AND instance_id IS NOT ?")?.exists([&original])?,
            "missing original Project Lead binding"
        );
        if missing_owner {
            db.execute("UPDATE builds SET project_lead_instance_id=?", [&original])?;
        }
        db.execute("UPDATE messages SET destination_instance_id=? WHERE channel_id IN ('general','intake','merges','escalations')",[original])?;
    }
    if profile {
        db.execute("UPDATE instances SET lifecycle='disabled' WHERE kind='director' AND lifecycle='active'",[])?;
    }
    db.execute_batch(include_str!("backfill.sql"))?;
    for &(table, label, col) in BINDINGS {
        db.execute_batch(&format!("UPDATE {table} SET {col}=(SELECT instance_id FROM instance_names WHERE name={table}.{label}) WHERE {col} IS NULL;
 CREATE TRIGGER IF NOT EXISTS bind_{table} AFTER INSERT ON {table} WHEN NEW.{col} IS NULL AND NEW.{label} IS NOT NULL BEGIN
 UPDATE {table} SET {col}=(SELECT instance_id FROM instance_names WHERE name=NEW.{label}) WHERE rowid=NEW.rowid;
 END;"))?;
    }
    if !Board::table_columns(db, "actor_cursors")?.contains("actor_instance_id") {
        db.execute_batch("ALTER TABLE actor_cursors RENAME TO old_cursors;
 CREATE TABLE actor_cursors(actor TEXT NOT NULL,channel_id TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,last_read_message_id INTEGER NOT NULL DEFAULT 0,actor_instance_id TEXT REFERENCES instances(id));
 CREATE UNIQUE INDEX cursor_instance ON actor_cursors(actor_instance_id,channel_id) WHERE actor_instance_id IS NOT NULL;
 CREATE UNIQUE INDEX cursor_other ON actor_cursors(actor,channel_id) WHERE actor_instance_id IS NULL;
 INSERT INTO actor_cursors SELECT coalesce(instance_id,actor),channel_id,max(last_read_message_id),instance_id FROM old_cursors LEFT JOIN (SELECT * FROM instance_names UNION ALL SELECT * FROM legacy_labels) ON name=actor GROUP BY coalesce(instance_id,actor),channel_id;
 DROP TABLE old_cursors;")?;
    }
    db.execute_batch("DROP TABLE legacy_labels;")?;
    db.execute_batch("CREATE TABLE IF NOT EXISTS board_routing(singleton INTEGER PRIMARY KEY CHECK(singleton=1), intake TEXT REFERENCES instances(id),checkout TEXT NOT NULL, explicit INTEGER NOT NULL);
    INSERT OR IGNORE INTO board_routing VALUES(1,(SELECT id FROM instances WHERE role='director' AND kind='director' AND is_default),'',NOT EXISTS(SELECT 1 FROM instances WHERE kind='director'));")?;
    if profile {
        db.execute("UPDATE board_routing SET intake=NULL, explicit=0", [])?;
    }
    super::specialists::migrate(db)?;
    db.execute_batch(include_str!("instances.sql"))?;
    let conflict = db
        .prepare(
            "SELECT id FROM specialist_jobs WHERE instance_id IS NULL
         UNION ALL SELECT w.id FROM wakes w JOIN turn_runs t ON w.claimed_by_turn_id=t.id
           WHERE w.status='running' AND w.target_instance_id IS NOT t.instance_id
         UNION ALL SELECT t.id FROM turn_runs t JOIN turn_runs p ON p.id=t.resumed_from_turn_id
           WHERE t.instance_id IS NOT p.instance_id OR t.build_id IS NOT p.build_id
         UNION ALL SELECT j.id FROM specialist_jobs j JOIN turn_runs t ON t.id=j.turn_id
           JOIN builds b ON b.id=j.build_id
           WHERE t.actor!=j.role||':'||b.slug OR t.build_id IS NOT j.build_id
         UNION ALL SELECT t.id FROM turn_runs t JOIN instances i ON i.id=t.instance_id
           WHERE i.kind='legacy' AND t.ended_at IS NULL AND t.reconcile_hold IS NOT NULL
         LIMIT 1",
        )?
        .query_row([], |r| r.get::<_, rusqlite::types::Value>(0))
        .optional()?;
    ensure!(
        conflict.is_none(),
        "ambiguous Board instance claim or retry/resume lineage at {conflict:?}"
    );
    ensure!(
        !db.prepare("PRAGMA foreign_key_check")?.exists([])?,
        "foreign key violation after instance upgrade"
    );
    Ok(())
}
pub(super) fn guards(db: &Connection) -> Result<()> {
    // A pre-upgrade process may have an open connection. Its SQL must fail
    // before any write, even if it already passed its own schema check.
    for table in db
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?
    {
        guard_table(db, &table)?;
    }
    Ok(())
}

pub(super) fn guard_table(db: &Connection, table: &str) -> Result<()> {
    ensure!(
        table.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "invalid table name"
    );
    for op in ["INSERT", "UPDATE", "DELETE"] {
        db.execute_batch(&format!("DROP TRIGGER IF EXISTS guard_{table}_{op}; CREATE TRIGGER guard_{table}_{op} BEFORE {op} ON {table} BEGIN SELECT ab_change_writer_v6(); END;"))?;
    }
    Ok(())
}

pub(crate) struct RunningJob {
    pub change_id: Option<String>,
    pub instance: String,
    pub turn: Option<String>,
    pub slug: String,
    pub build_id: String,
    pub role: String,
    pub write: bool,
}
/// A display label is not proof of job ownership. Legacy clients without
/// a turn can only identify an unambiguous running job.
pub(crate) fn running_job(
    db: &Connection,
    actor: &str,
    turn: Option<&str>,
) -> Result<Option<RunningJob>> {
    if !actor.contains(':')
        || actor.starts_with("schedule:")
        || super::is_external_agent_actor(actor)
    {
        return Ok(None);
    }
    let mut q=db.prepare_cached("SELECT j.instance_id,j.turn_id,b.slug,j.role,j.write_access,j.build_id,j.change_id FROM specialist_jobs j
 JOIN builds b ON b.id=j.build_id JOIN instances i ON i.id=j.instance_id
 LEFT JOIN turn_runs t ON t.id=j.turn_id
 WHERE j.status='running' AND i.lifecycle='active' AND i.build_id=b.id AND i.role=j.role
 AND j.role||':'||b.slug=?1 AND (?2 IS NULL OR t.id=?2)
 AND (j.turn_id IS NULL OR (t.actor=?1 AND t.instance_id=i.id AND t.build_id=b.id AND t.ended_at IS NULL)) LIMIT 2")?;
    let mut rows = q.query_map(params![actor, turn], |r| {
        Ok(RunningJob {
            change_id: r.get(6)?,
            instance: r.get(0)?,
            turn: r.get(1)?,
            slug: r.get(2)?,
            role: r.get(3)?,
            write: r.get(4)?,
            build_id: r.get(5)?,
        })
    })?;
    let job = rows.next().transpose()?;
    if rows.next().transpose()?.is_some() {
        return Ok(None);
    }
    Ok(job)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn interrupted_upgrade_and_competing_openers_keep_existing_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("board.db");
        let old = Connection::open(&path).unwrap();
        old.execute_batch(include_str!(
            "../../tests/fixtures/board_schema_pre_hooks.sql"
        ))
        .unwrap();
        old.execute(
            "INSERT INTO leases VALUES('supervisor','legacy','2099-01-01T00:00:00Z','a')",
            [],
        )
        .unwrap();
        assert!(
            Board::open_with_checkouts(&path, false, &[crate::board::changes::fixture()])
                .err()
                .unwrap()
                .to_string()
                .contains("legacy supervisor")
        );
        old.execute("DELETE FROM leases", []).unwrap();
        old.execute_batch("INSERT INTO leases VALUES('turn:','empty','2099','a');
 INSERT INTO leases VALUES('turn:ops','orphan-hold:t','2099-01-01T00:00:00Z','a');
 INSERT INTO turn_runs(id,actor,runner,started_at,runner_session_id,reconcile_hold,proc_pgid) VALUES('t','ops','codex','a','native','unverified',42);
 INSERT INTO wakes(target,reason,status,created_at,claimed_by_turn_id) VALUES('director','mention','running','a','t');
 INSERT INTO timers VALUES('later','ops','general','note','2099','pending','a');
 INSERT INTO actor_cursors VALUES('ops','general',9),('coder:seed','general',7);
 INSERT INTO specialist_jobs(id,build_id,role,prompt,write_access,status,created_at,retry_of_job_id,retry_mode)
 VALUES('one','bld_seed','coder','a',1,'interrupted','a',NULL,NULL),
 ('two','bld_seed','coder','b',1,'running','b','one','fresh_retry'),
 ('three','bld_seed','coder','c',1,'running','c',NULL,NULL);").unwrap();
        assert!(
            Board::open_with_checkouts(&path, false, &[crate::board::changes::fixture()])
                .err()
                .unwrap()
                .to_string()
                .contains("ambiguous")
        );
        assert!(Board::table_columns(&old, "instances").unwrap().is_empty());
        old.execute("UPDATE wakes SET target='ops'", []).unwrap();
        let join = std::thread::spawn({
            let path = path.clone();
            move || {
                Board::open_with_checkouts(&path, false, &[crate::board::changes::fixture()])
                    .unwrap()
            }
        });
        let mut b =
            Board::open_with_checkouts(&path, false, &[crate::board::changes::fixture()]).unwrap();
        drop(join.join().unwrap());
        assert!(old.execute("DELETE FROM wakes", []).is_err());
        assert_eq!(b.latest_event_id().unwrap(), 0);
        assert!(b.instance("").unwrap().is_none());
        assert_eq!(b.instance("ops").unwrap().unwrap().lifecycle, "disabled");
        assert_eq!(b.get_cursor("ops", "general").unwrap(), 9);
        assert_eq!(
            b.get_active_lease("turn:ops").unwrap().unwrap().holder,
            "orphan-hold:t"
        );
        assert!(b.conn().prepare("SELECT 1 FROM wakes w JOIN turn_runs t ON t.id=w.claimed_by_turn_id JOIN timers s ON s.target_instance_id=t.instance_id WHERE w.target_instance_id='ops' AND t.reconcile_hold='unverified' AND proc_pgid=42 AND runner_session_id='native' AND s.fire_at='2099'").unwrap().exists([]).unwrap());
        assert_eq!(
            b.conn()
                .query_row(
                    "SELECT count(*) FROM specialist_jobs WHERE instance_id='coder:one'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            2
        );
        assert!(b.instance("coder:three").unwrap().is_some());
        assert!(b.instance("coder:seed").unwrap().is_none());
        b.post_message("build-seed", None, "user", "@lead:", &[])
            .unwrap();
        b.insert_reconcile_requests(&["t".into()], "director", "test")
            .unwrap();
        // Reopening an earlier instance schema also repairs incorrect, non-null ownership.
        b.conn()
            .execute_batch(
                "DROP TRIGGER bind_reconcile_turn;
            UPDATE reconcile_requests SET instance_id='director';",
            )
            .unwrap();
        drop(b);
        let b =
            Board::open_with_checkouts(&path, false, &[crate::board::changes::fixture()]).unwrap();
        assert!(
            b.conn()
                .prepare(
                    "SELECT 1 FROM reconcile_requests WHERE instance_id='ops' AND actor='director'"
                )
                .unwrap()
                .exists([])
                .unwrap()
        );
        assert_eq!(b.list_pending_wakes(Some("lead:seed")).unwrap().len(), 1);
        assert!(
            !old.prepare("PRAGMA foreign_key_check")
                .unwrap()
                .exists([])
                .unwrap()
        );
    }
}
