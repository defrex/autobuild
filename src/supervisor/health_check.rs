//! `## Health Check` prompt section for Director turns that claimed a `health_check` wake
//! (ADR 016 §2, runtime.md §1). The snapshot is read from the Board at dispatch; formatting is
//! pure so it can be unit-tested.

use anyhow::Result;
use chrono::{DateTime, Utc};

use crate::board::health::{BuildHealthSignals, HEALTH_CHECK_REASON, TicketSourceScope};
use crate::board::{Board, Ticket, Wake};
use crate::config::Config;
use crate::tickets::intake::markdown_inline_code;

/// Same cap as the Director prompt's `## Ready Tickets` block.
pub const HEALTH_CHECK_QUEUE_MAX_ITEMS: usize = 50;

#[cfg(test)]
thread_local! {
    /// Test failpoint: makes [`build_health_check_snapshot`] fail on this thread.
    pub static FAIL_HEALTH_SNAPSHOT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// One non-terminal build's health line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildHealth {
    pub slug: String,
    pub ticket_id: Option<String>,
    pub status: String,
    pub stage: String,
    pub signals: BuildHealthSignals,
}

impl BuildHealth {
    /// Orphaned: no running turn, no pending/running Lead wake and no armed timer. A queued
    /// specialist job does not count (nothing would wake the Lead when it finishes launching).
    pub fn is_orphaned(&self) -> bool {
        self.signals.is_orphaned()
    }
}

/// Restart state for the health-check `Restart ready` line (ADR 021 §4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartLine {
    pub running: String,
    /// Newer on-disk version; `None` when only a request is pending.
    pub on_disk: Option<String>,
    pub pending_mode: Option<crate::board::restart::RestartMode>,
}

impl RestartLine {
    /// `None` unless a newer version is on disk or a restart request is pending.
    pub fn from_board(board: &Board) -> Option<Self> {
        let rt = board.supervisor_runtime().ok().flatten();
        let req = board.restart_request().ok().flatten();
        let on_disk = rt
            .as_ref()
            .and_then(|r| r.restart_ready())
            .map(str::to_string);
        if on_disk.is_none() && req.is_none() {
            return None;
        }
        Some(Self {
            running: rt
                .map(|r| r.running_version)
                .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string()),
            on_disk,
            pending_mode: req.map(|r| r.mode),
        })
    }

    pub fn render(&self) -> String {
        match (&self.on_disk, self.pending_mode) {
            (Some(on_disk), Some(mode)) => format!(
                "Restart ready: running {}, {on_disk} on disk; restart pending ({mode})",
                self.running
            ),
            (Some(on_disk), None) => {
                format!("Restart ready: running {}, {on_disk} on disk", self.running)
            }
            (None, Some(mode)) => format!("Restart pending ({mode})"),
            (None, None) => String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthCheckSnapshot {
    /// Non-terminal builds (`active|waiting|blocked|ready_to_merge`).
    pub capacity_used: usize,
    /// `runtime.max_concurrent_turns`.
    pub capacity_total: usize,
    /// Promotable ready tickets, in promotion order.
    pub queue: Vec<Ticket>,
    pub builds: Vec<BuildHealth>,
    /// Every claimed wake is a health check (no other trigger this turn).
    pub only_trigger: bool,
    /// A newer `ab` on disk or a pending restart (ADR 021 §4).
    pub restart: Option<RestartLine>,
    pub upgrades: Option<String>,
}

/// Reads the health-check snapshot for a Director turn that claimed `claimed` wakes.
pub fn build_health_check_snapshot(
    board: &Board,
    config: &Config,
    claimed: &[Wake],
) -> Result<HealthCheckSnapshot> {
    #[cfg(test)]
    if FAIL_HEALTH_SNAPSHOT.with(|f| f.get()) {
        anyhow::bail!("injected health snapshot failure");
    }
    let scope = TicketSourceScope::Tracker(config.tickets.source_id());
    let owner = claimed
        .first()
        .filter(|w| !w.target.is_empty())
        .map_or("director", |w| w.target.as_str());
    let intake = config
        .tickets
        .project_lead
        .as_deref()
        .map_or(board.is_intake(owner)?, |lead| {
            config.stored_role(lead) == owner
        });
    let may_restart = config.roster.is_none()
        || board
            .instance(owner)?
            .is_some_and(|i| config.actor_has_capability(config.declared_role(&i), "restart"));
    let mut non_terminal = board.list_builds(false)?;
    non_terminal.retain(|b| b.project_lead_instance_id == owner);
    let mut builds = Vec::with_capacity(non_terminal.len());
    for b in &non_terminal {
        builds.push(BuildHealth {
            slug: b.slug.clone(),
            ticket_id: b.ticket_id.clone(),
            status: b.status.clone(),
            stage: b.stage.clone(),
            signals: board.build_health_signals(b)?,
        });
    }
    builds.sort_by(|a, b| a.slug.cmp(&b.slug));
    Ok(HealthCheckSnapshot {
        capacity_used: non_terminal.len(),
        capacity_total: config.runtime.max_concurrent_turns,
        queue: if intake {
            board.list_promotable_ready_tickets(scope)?
        } else {
            vec![]
        },
        builds,
        only_trigger: claimed.iter().all(|w| w.reason == HEALTH_CHECK_REASON),
        upgrades: if intake {
            crate::runner::format_mechanical_upgrades(&board.list_open_mechanical_upgrade_prs()?)
        } else {
            Default::default()
        },
        restart: if may_restart {
            RestartLine::from_board(board)
        } else {
            None
        },
    })
}

fn yes_no(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

fn parse_utc(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

/// `2026-12-05T10:00:00Z` for parseable instants, the raw text otherwise.
fn display_instant(raw: &str) -> String {
    parse_utc(raw)
        .map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|| raw.to_string())
}

/// Compact age such as `42m`, `3h12m`, `2d4h`; `None` for unparseable or future instants.
fn age(raw: &str, now: DateTime<Utc>) -> Option<String> {
    let secs = now.signed_duration_since(parse_utc(raw)?).num_seconds();
    if secs < 0 {
        return None;
    }
    let (d, h, m) = (secs / 86_400, (secs % 86_400) / 3600, (secs % 3600) / 60);
    Some(if d > 0 {
        format!("{d}d{h}h")
    } else if h > 0 {
        format!("{h}h{m}m")
    } else if m > 0 {
        format!("{m}m")
    } else {
        "<1m".to_string()
    })
}

fn format_build_line(b: &BuildHealth, now: DateTime<Utc>) -> String {
    let ticket = b
        .ticket_id
        .as_deref()
        .map(|id| format!(" (ticket `{id}`)"))
        .unwrap_or_default();
    let last_post = match &b.signals.last_post {
        Some((at, author)) => {
            let ago = age(at, now)
                .map(|a| format!(" ({a} ago)"))
                .unwrap_or_default();
            format!("last post {} by `{author}`{ago}", display_instant(at))
        }
        None => "no posts".to_string(),
    };
    let s = &b.signals;
    let orphaned = if b.is_orphaned() {
        " — **ORPHANED** (no running turn, pending wake, or armed timer)"
    } else {
        ""
    };
    format!(
        "- `{}`{ticket} [{}, stage={}] {last_post} — running_turn={} pending_wake={} armed_timer={} queued_job={}{orphaned}",
        b.slug,
        b.status,
        b.stage,
        yes_no(s.running_turn),
        yes_no(s.pending_wake),
        yes_no(s.armed_timer),
        yes_no(s.queued_job),
    )
}

/// Renders the `## Health Check` section (no leading/trailing blank lines).
pub fn format_health_check_section(snap: &HealthCheckSnapshot, now: DateTime<Utc>) -> String {
    let mut out = String::from("## Health Check\n");
    out.push_str(if snap.only_trigger {
        "Periodic health check — no other trigger this turn. Act only if something below needs it; otherwise exit without posting or touching the Briefing.\n"
    } else {
        "Periodic health check coalesced with other wakes this turn. Handle those normally, and also review the items below.\n"
    });
    let room = snap.capacity_total.saturating_sub(snap.capacity_used);
    out.push_str(&format!(
        "Capacity: {} non-terminal builds / {} (max_concurrent_turns) — room for {room}\n",
        snap.capacity_used, snap.capacity_total
    ));
    if let Some(text) = &snap.upgrades {
        out.push_str(text);
        out.push('\n');
    }
    if let Some(line) = &snap.restart {
        out.push_str(&line.render());
        out.push('\n');
    }

    out.push_str("### Unblocked Ready Tickets (promotion order)\n");
    if snap.queue.is_empty() {
        out.push_str("(none)\n");
    }
    for (i, t) in snap
        .queue
        .iter()
        .take(HEALTH_CHECK_QUEUE_MAX_ITEMS)
        .enumerate()
    {
        out.push_str(&format!(
            "{}. `{}` [{}] created {} — {}\n",
            i + 1,
            t.id,
            t.priority,
            display_instant(&t.created_at),
            markdown_inline_code(&t.title)
        ));
    }
    if snap.queue.len() > HEALTH_CHECK_QUEUE_MAX_ITEMS {
        out.push_str(&format!(
            "(… {} more; `ab ticket list --status ready`)\n",
            snap.queue.len() - HEALTH_CHECK_QUEUE_MAX_ITEMS
        ));
    }

    out.push_str("### Builds\n");
    if snap.builds.is_empty() {
        out.push_str("(none)\n");
    }
    for b in &snap.builds {
        out.push_str(&format_build_line(b, now));
        out.push('\n');
    }
    out.truncate(out.trim_end().len());
    out
}

#[cfg(test)]
mod tests;
