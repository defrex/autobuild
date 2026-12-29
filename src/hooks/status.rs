//! The `ab status` hooks section: a read-only join of the configured hooks and `hook_cursors`.

use std::path::Path;

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::board::hooks::HookCursor;
use crate::config::Config;
use crate::duration_fmt::{format_duration_short, format_elapsed_ms, secs_until_ceil};

/// One configured hook's delivery health.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HookStatus {
    pub name: String,
    pub enabled: bool,
    /// `ok` | `failing` | `pending` (no cursor yet: `ab up` has not started it) | `disabled`.
    pub state: String,
    pub delivered: i64,
    pub last_success_at: Option<String>,
    pub failing_since: Option<String>,
    pub attempts: i64,
    pub next_attempt_at: Option<String>,
    pub last_error: Option<String>,
    /// `MAX(board_events.id) - cursor`: a sequence distance, not an exact count (ids can have
    /// gaps and include rows the hook filters out).
    pub backlog_estimate: Option<i64>,
    pub log_path: String,
}

/// Statuses of every configured hook (enabled or disabled), by name.
pub fn hook_statuses(
    config: &Config,
    cursors: &[HookCursor],
    max_event_id: i64,
    repo_root: &Path,
) -> Vec<HookStatus> {
    statuses_in_state(
        &config.hooks,
        cursors,
        max_event_id,
        &crate::config::state_dir(repo_root),
    )
}
pub fn statuses_in_state(
    hooks: &std::collections::BTreeMap<String, crate::config::HookConfig>,
    cursors: &[HookCursor],
    max_event_id: i64,
    state_dir: &Path,
) -> Vec<HookStatus> {
    hooks
        .iter()
        .map(|(name, hook)| {
            let cursor = cursors.iter().find(|c| &c.hook == name);
            let state = if !hook.enabled {
                "disabled"
            } else {
                match cursor {
                    None => "pending",
                    Some(c) if c.failing_since.is_some() => "failing",
                    Some(_) => "ok",
                }
            };
            HookStatus {
                name: name.clone(),
                enabled: hook.enabled,
                state: state.to_string(),
                delivered: cursor.map_or(0, |c| c.delivered),
                last_success_at: cursor.and_then(|c| c.last_success_at.clone()),
                failing_since: cursor.and_then(|c| c.failing_since.clone()),
                attempts: cursor.map_or(0, |c| c.attempts),
                next_attempt_at: cursor.and_then(|c| c.next_attempt_at.clone()),
                last_error: cursor.and_then(|c| c.last_error.clone()),
                backlog_estimate: cursor.map(|c| (max_event_id - c.last_event_id).max(0)),
                log_path: state_dir
                    .join("hooks")
                    .join(format!("{name}.log"))
                    .display()
                    .to_string(),
            }
        })
        .collect()
}

fn ago(raw: &str, now: DateTime<Utc>) -> Option<String> {
    let at = DateTime::parse_from_rfc3339(raw).ok()?.with_timezone(&Utc);
    let ms = (now - at).num_milliseconds();
    (ms >= 0).then(|| format!("{} ago", format_elapsed_ms(ms)))
}

fn one_line(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let tail: String = flat
        .chars()
        .rev()
        .take(max)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("…{tail}")
}

/// One `Hooks (N):` line (without the leading bullet).
pub fn format_hook_status_line(h: &HookStatus, now: DateTime<Utc>) -> String {
    let mut parts: Vec<String> = Vec::new();
    match h.state.as_str() {
        "disabled" => return format!("{}: disabled", h.name),
        "pending" => parts.push("not started (starts with `ab up`)".to_string()),
        "failing" => {
            let since = h.failing_since.as_deref().unwrap_or("?");
            parts.push(format!("failing since {since}"));
            parts.push(format!("attempt {}", h.attempts));
            if let Some(secs) = h
                .next_attempt_at
                .as_deref()
                .and_then(|at| secs_until_ceil(at, now))
            {
                parts.push(if secs > 0 {
                    format!("next retry in {}", format_duration_short(secs))
                } else {
                    "retrying now".to_string()
                });
            }
        }
        _ => {
            parts.push("ok".to_string());
            parts.push(format!("delivered {}", h.delivered));
            match h.last_success_at.as_deref().and_then(|at| ago(at, now)) {
                Some(a) => parts.push(format!("last {a}")),
                None => parts.push("nothing delivered yet".to_string()),
            }
        }
    }
    if let Some(b) = h.backlog_estimate {
        parts.push(format!("backlog ≈ {b}"));
    }
    if h.state == "failing"
        && let Some(err) = h.last_error.as_deref().filter(|e| !e.trim().is_empty())
    {
        parts.push(one_line(err, 120));
    }
    format!("{}: {}", h.name, parts.join(" · "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::HookConfig;

    fn cursor(hook: &str) -> HookCursor {
        HookCursor {
            hook: hook.to_string(),
            incarnation: "i".to_string(),
            last_event_id: 40,
            delivered: 12,
            last_success_at: Some("2026-12-08T10:00:00+00:00".to_string()),
            last_attempt_at: None,
            next_attempt_at: None,
            failing_since: None,
            attempts: 0,
            last_error: None,
            failure_reported: false,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn statuses_and_lines() {
        let mut cfg = Config::default();
        for (name, enabled) in [("a", true), ("b", true), ("c", true), ("d", false)] {
            cfg.hooks.insert(
                name.to_string(),
                HookConfig {
                    command: Some("x".to_string()),
                    enabled,
                    ..HookConfig::default()
                },
            );
        }
        let mut failing = cursor("b");
        failing.failing_since = Some("2026-12-08T09:00:00+00:00".to_string());
        failing.attempts = 7;
        failing.next_attempt_at = Some("2026-12-08T10:02:40+00:00".to_string());
        failing.last_error = Some("exit 1:\nboom\n  bad".to_string());
        let st = hook_statuses(&cfg, &[cursor("a"), failing], 45, Path::new("/repo"));
        assert_eq!(
            st.iter().map(|s| s.state.as_str()).collect::<Vec<_>>(),
            ["ok", "failing", "pending", "disabled"]
        );
        assert_eq!(st[0].backlog_estimate, Some(5));
        assert_eq!(st[2].backlog_estimate, None);
        assert_eq!(st[0].log_path, "/repo/.autobuild/hooks/a.log");
        let now = DateTime::parse_from_rfc3339("2026-12-08T10:02:00+00:00")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            format_hook_status_line(&st[0], now),
            "a: ok · delivered 12 · last 2m ago · backlog ≈ 5"
        );
        assert_eq!(
            format_hook_status_line(&st[1], now),
            "b: failing since 2026-12-08T09:00:00+00:00 · attempt 7 · next retry in 40s · backlog ≈ 5 · exit 1: boom bad"
        );
        assert_eq!(
            format_hook_status_line(&st[2], now),
            "c: not started (starts with `ab up`)"
        );
        assert_eq!(format_hook_status_line(&st[3], now), "d: disabled");
    }
}
