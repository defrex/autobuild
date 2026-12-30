//! Standalone reactive work. Addresses are permanent, physical homes are never rebound.
use super::{Board, instances, now_rfc3339, specialists::Phase};
use crate::config::{profile::ResolvedProfile, roster::Kind};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;

#[derive(PartialEq, serde::Serialize, serde::Deserialize, Clone, Debug)]
pub(crate) struct Pin {
    requested: String,
    pub(crate) home: String,
    dev: Option<i64>,
    ino: Option<i64>,
}
impl Pin {
    pub(crate) fn resolve(path: &Path) -> Result<Self> {
        ensure!(!path.as_os_str().is_empty(), "blank launch directory");
        let requested = std::path::absolute(path)?;
        let home = requested
            .canonicalize()
            .with_context(|| format!("missing home {}", requested.display()))?;
        let meta = home.metadata()?;
        ensure!(meta.is_dir(), "expected directory {}", home.display());
        #[cfg(unix)]
        let (dev, ino) = {
            use std::os::unix::fs::MetadataExt;
            (Some(meta.dev() as i64), Some(meta.ino() as i64))
        };
        #[cfg(not(unix))]
        let (dev, ino) = (None, None);
        Ok(Self {
            requested: requested.to_str().context("invalid home")?.into(),
            home: home.to_str().context("invalid home")?.into(),
            dev,
            ino,
        })
    }
    pub(crate) fn resource(&self) -> String {
        match (self.dev, self.ino) {
            (Some(d), Some(i)) => format!("worktree-write:physical:{d}-{i}"),
            _ => format!("worktree-write:physical:{}", self.home),
        }
    }
    pub(crate) fn read(db: &Connection, id: &str) -> Result<Option<Self>> {
        Ok(db
            .query_row(
                "SELECT requested,home,dev,ino FROM instance_home_pins WHERE instance_id=?",
                [id],
                |r| {
                    Ok(Self {
                        requested: r.get(0)?,
                        home: r.get(1)?,
                        dev: r.get(2)?,
                        ino: r.get(3)?,
                    })
                },
            )
            .optional()?)
    }
    pub(crate) fn insert(&self, db: &Connection, id: &str) -> Result<()> {
        db.execute(
            "INSERT INTO instance_home_pins(instance_id,requested,home,dev,ino) VALUES(?,?,?,?,?)",
            params![id, self.requested, self.home, self.dev, self.ino],
        )?;
        Ok(())
    }
    pub(crate) fn check(&self) -> Result<()> {
        ensure!(
            Self::resolve(Path::new(&self.requested))? == *self,
            "home replaced or redirected: {}",
            self.requested
        );
        Ok(())
    }
}
pub(super) fn chat(db: &Connection, id: &str, path: Option<&Path>) -> Result<()> {
    let pin = path.map(Pin::resolve).transpose()?;
    db.execute(
        "INSERT INTO instances(id,kind,role,address,home,lifecycle) VALUES(?1,'chat',?1,?1,coalesce(?2,(SELECT checkout FROM board_routing),''),'active')",
        params![id,pin.as_ref().map(|p|&p.home)],
    )?;
    if let Some(p) = pin {
        p.insert(db, id)?;
    }
    Ok(())
}
pub(crate) fn closing(db: &Connection, id: &str) -> Result<bool> {
    Ok(db
        .prepare_cached("SELECT 1 FROM assignments WHERE instance_id=? AND state!='active'")?
        .exists([id])?)
}
pub(crate) fn director(db: &Connection) -> Result<bool> {
    Ok(instances::lookup(db, "director")?
        .is_some_and(|i| i.lifecycle == "active" && i.kind == "director"))
}
pub(crate) fn check_home(db: &Connection, id: &str) -> Result<()> {
    if let Some(pin) = Pin::read(db, id)? {
        pin.check()?;
    }
    ensure!(!closing(db, id)?, "terminating assignment");
    Ok(())
}
pub fn check_turn(db: &Connection, id: &str, role: &str, turn: &str, home: &Path) -> Result<()> {
    check_build_turn(db, id, role, turn, home, None, Phase::Running)
}

pub(crate) fn check_build_turn(
    db: &Connection,
    id: &str,
    role: &str,
    turn: &str,
    home: &Path,
    slug: Option<&str>,
    phase: Phase,
) -> Result<()> {
    if let Some(j) = instances::running_job(db, id, Some(turn))? {
        ensure!(slug==Some(j.slug.as_str()) && role==j.role && db.prepare(
            "SELECT 1 FROM turn_bindings b JOIN instance_home_pins p ON p.instance_id=? JOIN instances i ON i.id=p.instance_id JOIN builds a ON i.build_id=a.id
             WHERE b.turn_id=? AND i.home=b.home AND b.home=? AND b.home=p.home AND b.requested=p.requested AND b.dev IS p.dev AND b.ino IS p.ino AND a.status NOT IN ('merged','aborted')"
        )?.exists(params![j.instance,turn,home.to_str()])?,"stale specialist binding");
        return super::specialists::check_pins(db, &j.instance, phase);
    }
    let live = db
        .prepare(
            "SELECT 1 FROM turn_bindings b
         JOIN turn_runs t ON t.id=b.turn_id
         JOIN instances i ON i.id=t.instance_id
         JOIN instance_home_pins p ON p.instance_id=i.id
         WHERE i.id=?1 AND t.actor=?1 AND i.role=?2 AND t.id=?3 AND t.ended_at IS NULL
           AND i.lifecycle='active' AND b.home=?4 AND p.home=b.home AND p.requested=b.requested
           AND b.dev IS p.dev AND b.ino IS p.ino AND i.home=b.home AND t.build_id IS i.build_id
           AND ((?5 IS NULL AND t.build_id IS NULL) OR
             (i.kind='lead' AND EXISTS(SELECT 1 FROM builds WHERE id=t.build_id AND slug=?5
               AND lead_instance_id=i.id AND status NOT IN ('merged','aborted'))))",
        )?
        .exists(params![id, role, turn, home.to_str(), slug])?;
    ensure!(live, "stale or mismatched managed turn");
    check_home(db, id)
}

#[derive(serde::Serialize)]
pub struct Assigned {
    pub address: String,
    pub role: String,
    pub home: String,
    pub assignment_id: String,
}

pub struct Request<'a> {
    pub role: &'a str,
    pub dir: &'a Path,
    pub name: Option<&'a str>,
    pub prompt: &'a str,
    pub channel: &'a str,
    pub thread: Option<i64>,
}
fn creator(db: &Connection, p: &ResolvedProfile, actor: &str) -> Result<Option<String>> {
    if actor == "user" {
        return Ok(None);
    }
    let i = instances::lookup(db, actor)?.context("managed caller required")?;
    let turn = std::env::var("AB_TURN_ID")?;
    check_turn(db, &i.id, &i.role, &turn, Path::new(&i.home))?;
    let current = p
        .roster
        .get(&i.role)
        .is_some_and(|r| r.allow.iter().any(|a| a == "spawn" || a == "*"));
    let authorized = db
        .prepare("SELECT 1 FROM turn_bindings,json_each(grants) WHERE turn_id=? AND value IN ('spawn','*')")?
        .exists([turn])?;
    ensure!(current && authorized, "spawn permission required");
    Ok(Some(i.id))
}
impl Board {
    pub fn profile_target(&self, p: &ResolvedProfile, name: &str) -> Result<String> {
        let id = instances::delivery(self.conn(), name)?;
        let i = self.instance(&id)?.context("unknown managed target")?;
        ensure!(
            (i.kind == "chat" && !self.chat_is_archived(&i.id)?)
                || (i.kind == "director"
                    && p.roster
                        .get(&i.role)
                        .is_some_and(|r| r.kind == Kind::ProjectLead && r.has_bare_instance()))
                || (i.kind == "lead"
                    && p.roster
                        .get("lead")
                        .is_some_and(|r| r.kind == Kind::BuildLead))
                || (i.kind == "reactive"
                    && p.roster
                        .get(&i.role)
                        .is_some_and(|r| r.kind == Kind::Reactive
                            && (i.assignment_id.is_some() || r.has_bare_instance()))),
            "inactive profile target"
        );
        Ok(id)
    }
    pub(crate) fn effective_grants(&self, id: &str, allowed: &[String]) -> Result<Vec<String>> {
        let stored = self
            .conn()
            .query_row(
                "SELECT grants FROM assignments WHERE instance_id=?",
                [id],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        let Some(grants) = stored else {
            return Ok(allowed.to_vec());
        };
        let mut grants: Vec<String> = serde_json::from_str(&grants)?;
        grants.retain(|g| allowed.contains(g));
        Ok(grants)
    }

    pub fn sync_profile(&mut self, p: &ResolvedProfile) -> Result<()> {
        let tx = self.write_tx()?;
        Self::sync_defaults(&tx, &p.roster, true)?;
        let mut roles = vec![];
        let mut defaults = vec![];
        for (name, r) in p.roster.iter().filter(|(_, r)| r.kind == Kind::Reactive) {
            roles.push(name);
            if !r.has_bare_instance() {
                continue;
            }
            defaults.push(name);
            let home = r.home.as_ref().unwrap();
            if let Some(pin) = Pin::read(&tx, name)? {
                ensure!(
                    Path::new(&pin.requested) == home,
                    "changed home declaration for {name}"
                );
                continue;
            }
            let pin = Pin::resolve(home)?;
            if let Some(i) = instances::lookup(&tx, name)? {
                ensure!(
                    i.id == name
                        && i.kind == "reactive"
                        && i.lifecycle != "retired"
                        && (i.home.is_empty() || i.home == pin.home),
                    "reserved instance {name}"
                );
                tx.execute(
                    "UPDATE instances SET home=? WHERE id=?",
                    params![pin.home, name],
                )?;
            } else {
                tx.execute(
                    "INSERT INTO instances(id,kind,role,address,home,lifecycle,is_default) VALUES(?1,'reactive',?1,?1,?2,'active',1)",
                    params![name,pin.home],
                )?;
            }
            pin.insert(&tx, name)?;
        }
        for name in &defaults {
            tx.execute(
                "UPDATE instance_home_pins SET grants=? WHERE instance_id=?",
                params![
                    serde_json::to_string(&p.roster.get(name).unwrap().allow)?,
                    name
                ],
            )?;
        }
        tx.execute(
            "UPDATE instances SET lifecycle=CASE
               WHEN is_default AND role IN (SELECT value FROM json_each(?1)) THEN 'active'
               WHEN assignment_id IS NOT NULL AND role IN (SELECT value FROM json_each(?2)) THEN 'active'
               ELSE 'disabled' END
             WHERE kind='reactive' AND lifecycle!='retired'",
            params![
                serde_json::to_string(&defaults)?,
                serde_json::to_string(&roles)?
            ],
        )?;
        tx.commit()?;
        self.refresh_homes()
    }
    pub fn refresh_homes(&mut self) -> Result<()> {
        let pins = self
            .conn()
            .prepare(
                "SELECT instance_id,hold,requested,p.home,dev,ino,
             EXISTS(SELECT 1 FROM specialist_jobs j WHERE j.instance_id=p.instance_id AND j.status='queued')
             FROM instance_home_pins p JOIN instances ON id=instance_id WHERE lifecycle='active'
             AND (kind!='specialist' OR EXISTS(SELECT 1 FROM specialist_jobs j WHERE j.instance_id=p.instance_id AND j.status IN ('running','queued')))",
            )?
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    Pin {
                        requested: r.get(2)?,
                        home: r.get(3)?,
                        dev: r.get(4)?,
                        ino: r.get(5)?,
                    },
                    if r.get(6)? { Phase::Launch } else { Phase::Running },
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, old, pin, phase) in pins {
            let reason = pin
                .check()
                .and_then(|_| super::specialists::check_target(self.conn(), &id, phase))
                .err()
                .map(|e| format!("{e:#}"));
            if old != reason {
                let tx = self.write_tx()?;
                if tx.execute(
                    "UPDATE instance_home_pins SET hold=? WHERE instance_id=? AND hold IS ?",
                    params![reason, id, old],
                )? == 1
                    && let Some(msg) = reason
                {
                    tx.execute(
                        "INSERT INTO messages(channel_id,author,body,created_at) VALUES('escalations','system',?,?)",
                        params![format!("Holding {id}: {msg}. Restore the original directory."),now_rfc3339()],
                    )?;
                }
                tx.commit()?;
            }
        }
        Ok(())
    }
    pub fn profile_instances(&self) -> Result<Vec<serde_json::Value>> {
        self.agents(true, None)
    }

    /// A missing pin is normal for legacy and checkout agents.
    pub fn agents(&self, all: bool, only: Option<&str>) -> Result<Vec<serde_json::Value>> {
        use serde_json::json;
        let mut query = self.conn().prepare(
            "WITH jobs AS (
                SELECT id,instance_id,status,result_summary,change_id,
                       row_number() OVER (PARTITION BY instance_id ORDER BY created_at DESC,rowid DESC) AS n
                FROM specialist_jobs WHERE ?2 IS NULL OR instance_id=?2
             )
             SELECT i.id AS instance_id,i.address,i.role,i.kind,coalesce(p.home,i.home) AS home,
             i.lifecycle,coalesce(i.assignment_id,j.id) AS assignment_id,p.hold,
             coalesce(a.state,j.status) AS state,coalesce(a.result,j.result_summary) AS result,
             p.requested,coalesce(i.build_id,a.build_id) AS build_id,j.change_id,c.name AS change,
             CASE WHEN r.paused THEN coalesce(r.reason,'paused') END AS role_pause
             FROM instances i LEFT JOIN instance_home_pins p ON i.id=p.instance_id
             LEFT JOIN assignments a ON i.id=a.instance_id
             LEFT JOIN jobs j ON j.instance_id=i.id AND j.n=1
             LEFT JOIN changes c ON c.id=j.change_id
             LEFT JOIN role_circuit_breakers r ON r.role=i.role
             WHERE (?1 OR i.lifecycle!='retired') AND (?2 IS NULL OR i.id=?2) ORDER BY i.address")?;
        let rows = query.query_map(params![all, only], |r| {
            let mut obj = json!({});
            for (idx, k) in r.as_ref().column_names().into_iter().enumerate() {
                obj[k] = json!(r.get::<_, Option<String>>(idx)?);
            }
            Ok(obj)
        })?;
        let mut holds = std::collections::HashMap::<String, Vec<serde_json::Value>>::new();
        let mut held = self.conn().prepare(
            "SELECT instance_id,id,reconcile_hold FROM turn_runs
             WHERE ended_at IS NULL AND reconcile_hold IS NOT NULL AND instance_id IS NOT NULL
             ORDER BY started_at,id",
        )?;
        let mut turns = held.query([])?;
        while let Some(r) = turns.next()? {
            holds.entry(r.get(0)?).or_default().push(json!({
                "id":r.get::<_,String>(1)?,"hold":r.get::<_,String>(2)?
            }));
        }
        let mut agents = vec![];
        for row in rows {
            let mut row = row?;
            let id = row["instance_id"]
                .as_str()
                .context("missing instance")?
                .to_owned();
            row["held_turns"] = serde_json::Value::Array(holds.remove(&id).unwrap_or_default());
            if row["lifecycle"] == "active"
                && row["hold"].is_null()
                && let Some(pin) = Pin::read(self.conn(), &id)?
                && let Err(err) = pin.check()
            {
                row["hold"] = json!(err.to_string());
            }
            agents.push(row);
        }
        Ok(agents)
    }
    pub fn agent_history(&self, row: &mut serde_json::Value, viewer: &str) -> Result<()> {
        self.agent_histories(std::slice::from_mut(row), viewer)
    }

    /// Rank turns once for the whole picker, even when many historical instances
    /// share the same role. A turn may have claimed wakes from several channels.
    pub(crate) fn agent_histories(
        &self,
        rows: &mut [serde_json::Value],
        viewer: &str,
    ) -> Result<()> {
        use serde_json::{Value, json};
        let viewer = instances::canonical(self.conn(), viewer)?;
        let mut histories = std::collections::HashMap::<String, Vec<Value>>::new();
        let only = if let [a] = rows {
            a["instance_id"].as_str()
        } else {
            None
        };
        let mut query=self.conn().prepare(
            "WITH recent AS (
                SELECT id,instance_id,started_at,ended_at,build_id,
                  CASE WHEN ended_at IS NULL AND reconcile_hold IS NOT NULL THEN 'held'
                       WHEN ended_at IS NULL THEN 'running'
                       WHEN outcome='succeeded' OR (outcome IS NULL AND exit_code=0) THEN 'completed'
                       ELSE coalesce(outcome,'failed') END AS status,
                  row_number() OVER (PARTITION BY instance_id ORDER BY started_at DESC,rowid DESC) AS n
                FROM turn_runs WHERE instance_id IS NOT NULL AND (?1 IS NULL OR instance_id=?1)
             ), claimed AS (
                SELECT w.claimed_by_turn_id AS turn_id, group_concat(DISTINCT c.id) AS channels
                FROM wakes w JOIN channels c ON c.id=w.channel_id
                WHERE w.claimed_by_turn_id IS NOT NULL AND
                    (c.kind!='dm' OR ?2='user' OR c.peer_instance_id=?2)
                GROUP BY w.claimed_by_turn_id
             )
             SELECT t.instance_id,t.id,t.started_at,t.ended_at,t.status,coalesce(w.channels,bc.channel_id)
             FROM recent t LEFT JOIN claimed w ON w.turn_id=t.id
             LEFT JOIN build_channels bc ON bc.build_id=t.build_id
             WHERE t.n<=20 ORDER BY t.instance_id,t.n")?;
        let mut result = query.query(params![only, viewer])?;
        while let Some(r) = result.next()? {
            histories.entry(r.get(0)?).or_default().push(json!({
                "id":r.get::<_,String>(1)?,
                "started_at":r.get::<_,String>(2)?,
                "ended_at":r.get::<_,Option<String>>(3)?,
                "status":r.get::<_,String>(4)?,
                "channel":r.get::<_,Option<String>>(5)?
            }));
        }
        for row in rows {
            let id = row["instance_id"].as_str().context("missing instance")?;
            row["recent_turns"] = Value::Array(histories.remove(id).unwrap_or_default());
        }
        Ok(())
    }
    pub fn assign(
        &mut self,
        p: &ResolvedProfile,
        actor: &str,
        req: Request<'_>,
    ) -> Result<Assigned> {
        let role = p.roster.get(req.role).context("unknown role")?;
        ensure!(
            role.kind == Kind::Reactive && role.instantiable,
            "role is not instantiable as a standalone helper"
        );
        ensure!(!req.prompt.trim().is_empty(), "empty prompt");
        let id = uuid::Uuid::new_v4().simple().to_string();
        let suffix = req.name.unwrap_or(&id);
        ensure!(instances::valid_qualifier(suffix), "invalid qualifier");
        let address = format!("{}:{suffix}", req.role);
        let tx = self.write_tx()?;
        let requester = creator(&tx, p, actor)?;
        let ch = Self::get_channel_tx(&tx, req.channel)?.context("unknown reply channel")?;
        ensure!(
            ch.kind != "dm"
                && (ch.kind != "custom" || p.channels.get(&ch.id).is_some_and(|c| c.enabled))
                && ch.archived_at.is_none(),
            "shared writable reply channel required"
        );
        if let Some(t) = req.thread {
            ensure!(
                tx.prepare("SELECT 1 FROM messages WHERE id=? AND channel_id=?")?
                    .exists(params![t, ch.id])?,
                "wrong reply thread"
            );
        }
        let pin = Pin::resolve(req.dir)?;
        tx.execute(
            "INSERT INTO instances(id,address,role,kind,home,lifecycle,assignment_id) VALUES(?1,?1,?2,'reactive',?3,'active',?4)",
            params![address,req.role,pin.home,id],
        )?;
        pin.insert(&tx, &address)?;
        tx.execute(
            "INSERT INTO wakes(target,reason,channel_id,status,created_at) VALUES(?,'assignment',?,'pending',?)",
            params![address,ch.id,now_rfc3339()],
        )?;
        let wake = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO assignments(id,instance_id,requester,requester_instance_id,grants,prompt,channel,thread,initial_wake) VALUES(?,?,?,?,?,?,?,?,?)",
            params![id,address,actor,requester,serde_json::to_string(&role.allow)?,req.prompt,ch.id,req.thread,wake],
        )?;
        tx.commit()?;
        Ok(Assigned {
            assignment_id: id,
            address,
            role: req.role.to_owned(),
            home: pin.home,
        })
    }
    pub fn terminate_assignment(
        &mut self,
        p: &ResolvedProfile,
        actor: &str,
        name: &str,
    ) -> Result<()> {
        let tx = self.write_tx()?;
        let creator = creator(&tx, p, actor)?;
        let id = instances::recipient(&tx, name)?;
        let owned = tx.prepare(
            "SELECT 1 FROM assignments WHERE instance_id=?1 AND (?2 IS NULL OR requester_instance_id=?2)"
        )?.exists(params![id,creator])?;
        ensure!(owned, "not an owned assignment");
        tx.execute(
            "UPDATE assignments SET state='terminating' WHERE instance_id=? AND state='active'",
            [&id],
        )?;
        tx.execute(
            "UPDATE timers SET status='cancelled' WHERE target_instance_id=? AND status='pending'",
            [&id],
        )?;
        tx.execute(
            "UPDATE wakes
             SET status='done',processed_at=?
             WHERE target_instance_id=?
             AND claimed_by_turn_id IS NULL
             AND status!='done'",
            params![now_rfc3339(), id],
        )?;
        retire(&tx, &id)?;
        tx.commit()?;
        Ok(())
    }
    pub(crate) fn terminating(&mut self, guard: Option<&str>) -> Result<Vec<String>> {
        let tx = self.write_tx()?;
        if !super::lifecycle::supervisor_guard_tx(&tx, guard)? {
            return Ok(Vec::new());
        }
        let ids = tx
            .prepare("SELECT instance_id FROM assignments WHERE state='terminating'")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in ids {
            retire(&tx, &id)?;
        }
        let turns = tx
            .prepare(
                "SELECT t.id FROM assignments a JOIN turn_runs t USING(instance_id)
             WHERE state='terminating' AND ended_at IS NULL",
            )?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        tx.commit()?;
        Ok(turns)
    }
}
fn retire(db: &Connection, id: &str) -> Result<()> {
    let changed = db.execute(
        "UPDATE assignments SET state='terminated'
         WHERE instance_id=?1 AND state='terminating'
           AND NOT EXISTS(SELECT 1 FROM turn_runs WHERE instance_id=?1 AND ended_at IS NULL)",
        [id],
    )?;
    if changed > 0 {
        finish(db, id, None, "cancelled")?;
        db.execute("UPDATE instances SET lifecycle='retired' WHERE id=?", [id])?;
    }
    Ok(())
}

/// The conditional update is the single completion gate for result delivery,
/// including prelaunch cancellation. Caller owns the settlement transaction.
pub(crate) fn finish(db: &Connection, id: &str, turn: Option<&str>, result: &str) -> Result<()> {
    let now = now_rfc3339();
    let destination = db
        .query_row(
            "UPDATE assignments SET completed_at=?,completion_turn=?,result=?
         WHERE instance_id=? AND completed_at IS NULL
         RETURNING channel,thread,requester_instance_id",
            params![now, turn, result, id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((channel, thread, requester)) = destination else {
        return Ok(());
    };
    let mut message = db
        .query_row(
            "SELECT m.id FROM messages m JOIN turn_bindings b ON b.turn_id=m.author_turn_id
         WHERE m.author_instance_id=? AND b.initial AND m.channel_id=? AND m.thread_id IS ?
         ORDER BY m.id DESC LIMIT 1",
            params![id, channel, thread],
            |r| r.get::<_, i64>(0),
        )
        .optional()?;
    if message.is_none() || result != "succeeded" {
        db.execute(
            "INSERT INTO messages(channel_id,thread_id,author,body,created_at) VALUES(?,?,'system',?,?)",
            params![channel,thread,format!("Assignment {id}: {result}"),now],
        )?;
        message = Some(db.last_insert_rowid());
    }
    if let Some(peer) = requester
        && !closing(db, &peer)?
    {
        db.execute(
            "INSERT INTO wakes(target,reason,channel_id,message_id,status,created_at)
             SELECT id,'assignment_done',?,?,'pending',?
             FROM instances
             WHERE id=?
             AND lifecycle='active'",
            params![channel, message, now, peer],
        )?;
    }
    Ok(())
}

impl Board {
    pub(crate) fn destinations(&self, wakes: &[super::Wake]) -> Result<String> {
        let mut out = String::from(
            "\n## Reply destinations\nUse ab msg post CHANNEL [--thread ID] for each request.\n",
        );
        for w in wakes {
            if w.reason == "assignment" {
                let (task, ch, t) = self.conn().query_row(
                    "SELECT prompt,channel,thread FROM assignments WHERE initial_wake=?",
                    [w.id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<i64>>(2)?,
                        ))
                    },
                )?;
                out.push_str(&format!(
                    "Assignment: {task}\nReply with ab msg post {ch} {}\n",
                    t.map(|id| format!("--thread {id}")).unwrap_or_default()
                ));
            } else if let Some(ch) = &w.channel_id {
                let message = w
                    .message_id
                    .map(|id| self.get_message(id))
                    .transpose()?
                    .flatten();
                let thread = message
                    .as_ref()
                    .and_then(|m| m.thread_id)
                    .map(|id| format!(" --thread {id}"))
                    .unwrap_or_default();
                out.push_str(&format!(
                    "{} wake {}: ab msg post {ch}{thread} (message {:?})\n",
                    w.reason, w.id, w.message_id
                ));
            }
        }
        Ok(out)
    }
}

impl Board {
    pub fn profile_post(
        &mut self,
        p: &ResolvedProfile,
        channel: &str,
        thread: Option<i64>,
        actor: &str,
        body: &str,
        attachments: &[super::Attachment],
    ) -> Result<super::Message> {
        if let Some(ch) = self.get_channel(channel)?
            && ch.kind == "dm"
        {
            self.profile_target(p, ch.peer.as_deref().context("missing peer")?)?;
        }
        if self.get_channel(channel)?.is_some_and(|ch| {
            ch.archived_at.is_some()
                || (ch.kind == "custom" && !p.channels.get(&ch.id).is_some_and(|c| c.enabled))
        }) {
            anyhow::bail!("channel unavailable for posting")
        }
        let roles = p
            .roster
            .iter()
            .filter(|(_, r)| r.kind == crate::config::roster::Kind::Reactive)
            .map(|(n, _)| n.to_string())
            .collect::<Vec<_>>();
        let turn = std::env::var("AB_TURN_ID").ok();
        let responder = p
            .channels
            .get(channel)
            .and_then(|c| c.responder.as_deref())
            .map(|r| self.profile_target(p, r))
            .transpose()?;
        self.post_message_with_options(
            channel,
            thread,
            actor,
            body,
            attachments,
            crate::board::PostOptions {
                author_turn: turn.as_deref(),
                enabled_custom_reactive_roles: &roles,
                custom_responder: responder.as_deref(),
                ..Default::default()
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::functions::FunctionFlags;
    #[test]
    fn upgrade_replaces_previous_writer_even_on_already_migrated_boards() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("board.db");
        let mut board = Board::open_and_init(&path)?;
        board.seed_reactive("ops");
        board.add_instance_alias("ops", "ops:alias")?;
        board.post_message("general", None, "user", "preserve", &[])?;
        let events = board.latest_event_id()?;
        board.conn().execute_batch("DROP TABLE assignments; DROP TABLE instance_home_pins; DROP TABLE turn_bindings;
 CREATE TRIGGER instance_chat AFTER INSERT ON chat_agents BEGIN SELECT 1; END;
 DROP TRIGGER guard_messages_DELETE;
 CREATE TRIGGER guard_messages_DELETE BEFORE DELETE ON messages BEGIN SELECT ab_instance_writer(); END;
 INSERT INTO leases VALUES('supervisor','legacy','2099-01-01T00:00:00Z','a');")?;
        assert!(Board::init_profile(&path, &[]).is_err());
        board.conn().execute("DELETE FROM leases", [])?;
        drop(board);
        let prior = Connection::open(&path)?;
        for writer in [
            "ab_instance_writer",
            "ab_project_lead_writer_v2",
            "ab_assignment_writer",
            "ab_assignment_writer_v2",
            "ab_ticket_writer_v3",
        ] {
            prior.create_scalar_function(writer, 0, FunctionFlags::SQLITE_INNOCUOUS, |_| Ok(1))?;
        }
        let mut upgraded = Board::init_profile(&path, &[])?;
        assert_eq!(upgraded.latest_event_id()?, events);
        assert!(prior.execute("DELETE FROM messages", []).is_err());
        assert_eq!(upgraded.instance("ops:alias")?.unwrap().id, "ops");
        assert_eq!(
            upgraded.instance("director")?.unwrap().lifecycle,
            "disabled"
        );
        // Historical thread destinations and mentions must not wake the old profile Director.
        let pending = upgraded.list_pending_wakes(Some("director"))?.len();
        upgraded.post_message("general", Some(1), "user", "@director follow up", &[])?;
        assert_eq!(
            upgraded.list_pending_wakes(Some("director"))?.len(),
            pending
        );
        let (agent, ch) = upgraded.create_chat_at("claude", None, Some(tmp.path()))?;
        assert!(
            upgraded
                .conn()
                .prepare("SELECT 1 FROM channels WHERE id=? AND peer_instance_id=?")?
                .exists(params![ch.id, agent.peer])?
        );
        drop(upgraded);
        let reopened = Board::init_profile(&path, &[])?;
        assert!(instances::schema_current(reopened.conn())?);
        assert_eq!(reopened.get_message(1)?.unwrap().body, "preserve");
        Ok(())
    }
}
