//! Atomic, ownership-fenced declarative schedule execution.
use super::{Board, Message, PostOptions, forge::Guarded, lifecycle::supervisor_guard_tx};
use crate::{
    config::{Config, MissedPolicy, ScheduleConfig},
    schedule::{CronSchedule, TickBudget},
    timezone::parse_zone,
};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
#[derive(Debug, Clone, Serialize)]
pub struct ScheduleState {
    pub name: String,
    pub config_fingerprint: String,
    pub next_fire_at: String,
    pub last_fired_at: Option<String>,
    pub last_message_id: Option<i64>,
    pub fire_count: i64,
    pub updated_at: String,
}
fn states(c: &Connection) -> Result<Vec<ScheduleState>> {
    let mut q=c.prepare("SELECT name,config_fingerprint,next_fire_at,last_fired_at,last_message_id,fire_count,updated_at FROM schedule_state ORDER BY name")?;
    Ok(q.query_map([], |r| {
        Ok(ScheduleState {
            name: r.get(0)?,
            config_fingerprint: r.get(1)?,
            next_fire_at: r.get(2)?,
            last_fired_at: r.get(3)?,
            last_message_id: r.get(4)?,
            fire_count: r.get(5)?,
            updated_at: r.get(6)?,
        })
    })?
    .collect::<rusqlite::Result<_>>()?)
}
pub fn effective_zone(c: &Connection, s: &ScheduleConfig) -> Result<Tz> {
    if let Some(z) = &s.timezone {
        return parse_zone(z);
    }
    let z: Option<String> = c
        .query_row(
            "SELECT value FROM board_settings WHERE key='display_timezone'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(z.as_deref()
        .and_then(|z| parse_zone(z).ok())
        .unwrap_or(Tz::UTC))
}
fn fingerprint(s: &ScheduleConfig, z: Tz) -> Result<String> {
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(&s.cron, z.name(), &s.channel))?)
    ))
}
fn post(tx: &Transaction<'_>, c: &Config, n: &str, s: &ScheduleConfig, now: &str) -> Result<i64> {
    let channel = s.channel.as_deref().context("schedule channel missing")?;
    let responder = c.active_channel_responder(channel);
    let reactive_names = c.enabled_reactive_names();
    let id = Board::post_message_with_options_tx(
        tx,
        channel,
        None,
        &format!("schedule:{n}"),
        s.message.as_deref().context("schedule message missing")?,
        &[],
        PostOptions {
            custom_responder: responder,
            enabled_custom_reactive_roles: &reactive_names,
            ..Default::default()
        },
        now,
    )?;
    tx.prepare_cached("UPDATE schedule_state SET last_fired_at=?2,last_message_id=?3,fire_count=fire_count+1,updated_at=?2 WHERE name=?1")?.execute(params![n,now,id])?;
    Ok(id)
}
impl Board {
    pub fn list_schedule_states(&self) -> Result<Vec<ScheduleState>> {
        states(self.conn())
    }
    pub fn tick_schedules(
        &mut self,
        c: &Config,
        holder: &str,
        now: DateTime<Utc>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Guarded<usize>> {
        let mut budget = TickBudget::new(cancelled);
        budget.check_cancelled()?;
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, Some(holder))? {
            return Ok(Guarded::Fenced);
        }
        let old = states(&tx)?;
        let stamp = now.to_rfc3339();
        let mut posted = 0;
        let mut evaluations = std::collections::BTreeMap::new();
        for row in &old {
            if !c.schedules.get(&row.name).is_some_and(|s| s.enabled) {
                tx.prepare_cached("DELETE FROM schedule_state WHERE name=?1")?
                    .execute([&row.name])?;
            }
        }
        for (n, s) in &c.schedules {
            budget.check_cancelled()?;
            if !s.enabled {
                continue;
            }
            let z = effective_zone(&tx, s)?;
            let f = fingerprint(s, z)?;
            let rule = s.cron.as_deref().context("schedule cron missing")?;
            let cron = budget.evaluate(|_| CronSchedule::parse(rule))?;
            let previous = old.iter().find(|r| r.name == *n);
            if previous.is_none_or(|r| r.config_fingerprint != f) {
                let next = budget
                    .evaluate(|b| cron.next_with_budget(now, z, b))?
                    .to_rfc3339();
                tx.prepare_cached("INSERT INTO schedule_state(name,config_fingerprint,next_fire_at,updated_at) VALUES(?1,?2,?3,?4) ON CONFLICT(name) DO UPDATE SET config_fingerprint=excluded.config_fingerprint,next_fire_at=excluded.next_fire_at,updated_at=excluded.updated_at")?.execute(params![n,f,next,stamp])?;
                continue;
            }
            if s.channel
                .as_ref()
                .and_then(|ch| c.channels.get(ch))
                .is_some_and(|ch| !ch.enabled)
            {
                continue;
            }
            let due =
                DateTime::parse_from_rfc3339(&previous.unwrap().next_fire_at)?.with_timezone(&Utc);
            if due > now {
                continue;
            }
            let key = (s.cron.clone(), z.name(), due, format!("{:?}", s.missed));
            let (count, dropped, next) = if let Some(result) = evaluations.get(&key) {
                *result
            } else {
                let result = budget.evaluate(|b| {
                    Ok(match s.missed {
                        MissedPolicy::Each => {
                            let m = cron.missed_with_budget(due, now, z, b)?;
                            (m.tail.len(), m.total.saturating_sub(100), m.next)
                        }
                        MissedPolicy::Once => (1, 0, cron.next_with_budget(now, z, b)?),
                        MissedPolicy::Skip => (0, 0, cron.next_with_budget(now, z, b)?),
                    })
                })?;
                evaluations.insert(key, result);
                result
            };
            for _ in 0..count {
                budget.check_cancelled()?;
                post(&tx, c, n, s, &stamp)?;
                posted += 1;
            }
            if dropped > 0 {
                budget.check_cancelled()?;
                Self::post_message_with_options_tx(
                    &tx,
                    "escalations",
                    None,
                    "system",
                    &format!(
                        "Schedule {n}: dropped {dropped} earlier occurrences (replaying newest 100)."
                    ),
                    &[],
                    PostOptions {
                        suppress_mentions: true,
                        ..Default::default()
                    },
                    &stamp,
                )?;
            }
            tx.prepare_cached(
                "UPDATE schedule_state SET next_fire_at=?2,updated_at=?3 WHERE name=?1",
            )?
            .execute(params![n, next.to_rfc3339(), stamp])?;
        }
        budget.check_cancelled()?;
        if !supervisor_guard_tx(&tx, Some(holder))? {
            return Ok(Guarded::Fenced);
        }
        tx.commit()?;
        Ok(Guarded::Done(posted))
    }
    pub fn run_schedule(&mut self, c: &Config, n: &str, now: DateTime<Utc>) -> Result<Message> {
        let s = c.schedules.get(n).context("unknown schedule")?;
        if !s.enabled {
            bail!("schedule {n} is disabled")
        }
        if s.channel
            .as_ref()
            .and_then(|ch| c.channels.get(ch))
            .is_some_and(|ch| !ch.enabled)
        {
            bail!("schedule target channel is disabled")
        }
        let tx = self.write_tx()?;
        let z = effective_zone(&tx, s)?;
        let stamp = now.to_rfc3339();
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM schedule_state WHERE name=?1)",
            [n],
            |r| r.get(0),
        )?;
        if !exists {
            let next = CronSchedule::parse(s.cron.as_deref().context("schedule cron missing")?)?
                .next_after(now, z)?;
            tx.prepare_cached("INSERT INTO schedule_state(name,config_fingerprint,next_fire_at,updated_at) VALUES(?1,?2,?3,?4)")?.execute(params![n,fingerprint(s,z)?,next.to_rfc3339(),stamp])?;
        }
        let id = post(&tx, c, n, s, &stamp)?;
        tx.commit()?;
        self.get_message(id)?
            .context("posted schedule message missing")
    }
}
