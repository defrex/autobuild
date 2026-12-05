//! Runner selection with Director-driven, Board-backed overrides (ADR 009).
//!
//! The Board stores ephemeral `runner_overrides` rows keyed by scope (`director`, `default`, or a
//! build-scoped role). Resolution happens at every turn launch inside the launch-capture
//! transaction (`Board::begin_turn_launch`); this module holds the pure precedence/mapping rules
//! shared by the Board, the supervisor, and the CLI.

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::board::{Lease, RunnerOverride};
use crate::config::ResolvedRoleRunner;

/// Override scope for the Director (never affected by the `default` scope).
pub const DIRECTOR_SCOPE: &str = "director";
/// Override scope applying to every build-scoped role without a role-specific override.
pub const DEFAULT_SCOPE: &str = "default";
/// `set_by` value for overrides written by the runtime itself (Director auto-failover).
pub const SYSTEM_SET_BY: &str = "system";
/// Lease gating reactive Director dispatch after a give-up until its cooldown elapses.
pub const DIRECTOR_FALLBACK_HOLD_LEASE: &str = "director:fallback-hold";
/// Wake reason enqueued for `director` when a human lifts the fallback hold early.
pub const FALLBACK_HOLD_LIFTED_WAKE_REASON: &str = "fallback_hold_lifted";

/// Returns every valid override scope: `director`, `default`, and each non-Director role.
pub fn override_scopes() -> Vec<&'static str> {
    let mut scopes = vec![DIRECTOR_SCOPE, DEFAULT_SCOPE];
    scopes.extend(
        crate::skills::ALL_ROLES
            .iter()
            .copied()
            .filter(|r| *r != DIRECTOR_SCOPE),
    );
    scopes
}

pub fn valid_override_scope(scope: &str) -> bool {
    override_scopes().contains(&scope)
}

pub fn validate_override_scope(scope: &str) -> Result<()> {
    if valid_override_scope(scope) {
        Ok(())
    } else {
        bail!(
            "invalid override scope `{scope}` (expected one of: {})",
            override_scopes().join(", ")
        )
    }
}

/// Ordered override scopes consulted when launching a turn for `role` (most specific first).
/// Director consults only `director`; every other role consults `<role>` then `default`.
pub fn scopes_for_role(role: &str) -> Vec<String> {
    if role == DIRECTOR_SCOPE {
        vec![DIRECTOR_SCOPE.to_string()]
    } else {
        vec![role.to_string(), DEFAULT_SCOPE.to_string()]
    }
}

/// Where an effective runner came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunnerSource {
    Config,
    Override { scope: String, set_by: String },
}

/// The runner a turn launched with plus full launch-time provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveRunner {
    pub runner: ResolvedRoleRunner,
    pub source: RunnerSource,
    /// The full selected override row (post-activation for a pending Director failover row).
    pub selected_override: Option<RunnerOverride>,
    /// Revision of the primary scope consulted (`director` for Director, `<role>` otherwise),
    /// captured in the same transaction as the selection.
    pub scope_rev: i64,
}

impl EffectiveRunner {
    pub fn override_scope(&self) -> Option<&str> {
        self.selected_override.as_ref().map(|o| o.scope.as_str())
    }

    /// True when this launch runs on the runtime's automatic Director failover override.
    pub fn is_director_fallback(&self) -> bool {
        self.selected_override
            .as_ref()
            .is_some_and(|o| o.scope == DIRECTOR_SCOPE && o.set_by == SYSTEM_SET_BY)
    }
}

/// Maps a selected override (if any) onto the configured runner. An override replaces runner,
/// model, and args **wholesale**: omitted model/args are never inherited from config.
pub fn apply_override(
    config_runner: &ResolvedRoleRunner,
    selected: Option<&RunnerOverride>,
) -> (ResolvedRoleRunner, RunnerSource) {
    match selected {
        Some(o) => (
            ResolvedRoleRunner {
                runner: o.runner.clone(),
                model: o.model.clone(),
                args: o.args.clone(),
            },
            RunnerSource::Override {
                scope: o.scope.clone(),
                set_by: o.set_by.clone(),
            },
        ),
        None => (config_runner.clone(), RunnerSource::Config),
    }
}

/// Human-readable runner description used in notices and status output.
pub fn describe_runner(runner: &str, model: Option<&str>, args: &[String]) -> String {
    let mut out = format!("`{runner}`");
    if let Some(m) = model {
        out.push_str(&format!(" (model `{m}`)"));
    }
    if !args.is_empty() {
        out.push_str(&format!(" args {args:?}"));
    }
    out
}

pub use crate::duration_fmt::format_duration_short;
use crate::duration_fmt::secs_until_ceil;

/// Human expiry fragment for an override relative to `now`. The countdown rounds up to the
/// displayed unit (see [`format_duration_short`]).
pub fn describe_override_expiry(o: &RunnerOverride, now: DateTime<Utc>) -> String {
    if o.is_pending() {
        return format!(
            "pending — cooldown {} starts at first fallback launch",
            format_duration_short(o.pending_ttl_seconds.unwrap_or(0) as i64)
        );
    }
    match o
        .expires_at
        .as_deref()
        .and_then(|e| secs_until_ceil(e, now))
    {
        Some(left) if left <= 0 => "expired".to_string(),
        Some(left) => format!("expires in {}", format_duration_short(left)),
        None => "no expiry".to_string(),
    }
}

/// One-line human summary of an override, e.g.
/// `coder → codex (model gpt) by director, expires in 42m — quota reset`.
pub fn format_override_line(o: &RunnerOverride, now: DateTime<Utc>) -> String {
    let mut line = format!("{} → {}", o.scope, o.runner);
    if let Some(m) = &o.model {
        line.push_str(&format!(" (model {m})"));
    }
    if !o.args.is_empty() {
        line.push_str(&format!(" args {:?}", o.args));
    }
    if o.is_pending() {
        line.push_str(&format!(
            " ({}, {})",
            o.set_by,
            describe_override_expiry(o, now)
        ));
    } else {
        line.push_str(&format!(
            " by {}, {}",
            o.set_by,
            describe_override_expiry(o, now)
        ));
    }
    if !o.reason.is_empty() {
        line.push_str(&format!(" — {}", o.reason));
    }
    line
}

/// Active Director fallback hold (give-up cooldown), as surfaced by status, TUI, and Web.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectorFallbackHold {
    /// `retry_at`: when the hold lease, cooldown timer, and any surviving system override expire.
    pub until: String,
    /// Cooldown timer that retries the Director (from the lease holder `timer:<id>`).
    pub timer_id: Option<String>,
}

impl DirectorFallbackHold {
    pub fn from_lease(lease: &Lease) -> Self {
        Self {
            until: lease.expires_at.clone(),
            timer_id: lease.holder.strip_prefix("timer:").map(str::to_string),
        }
    }
}

/// Human hold line, e.g. `Director fallback hold until 2026-… (timer tmr_x), retry in 28m`.
pub fn format_hold_line(h: &DirectorFallbackHold, now: DateTime<Utc>) -> String {
    let mut line = format!("Director fallback hold until {}", h.until);
    if let Some(t) = &h.timer_id {
        line.push_str(&format!(" (timer {t})"));
    }
    if let Some(left) = secs_until_ceil(&h.until, now)
        && left > 0
    {
        line.push_str(&format!(", retry in {}", format_duration_short(left)));
    }
    line
}

/// Compact one-line summary for the TUI, e.g.
/// `coder→codex 42m · director→codex (system, pending)`. `None` when there are no overrides.
pub fn compact_overrides_summary(
    overrides: &[RunnerOverride],
    now: DateTime<Utc>,
) -> Option<String> {
    if overrides.is_empty() {
        return None;
    }
    let parts: Vec<String> = overrides
        .iter()
        .map(|o| {
            let mut p = format!("{}→{}", o.scope, o.runner);
            let system = o.set_by == SYSTEM_SET_BY;
            if o.is_pending() {
                p.push_str(" (system, pending)");
                return p;
            }
            if system {
                p.push_str(" (system)");
            }
            match o
                .expires_at
                .as_deref()
                .and_then(|e| secs_until_ceil(e, now))
            {
                Some(left) if left <= 0 => p.push_str(" expired"),
                Some(left) => p.push_str(&format!(" {}", format_duration_short(left))),
                None => {}
            }
            p
        })
        .collect();
    Some(parts.join(" · "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ovr(scope: &str, runner: &str, set_by: &str) -> RunnerOverride {
        RunnerOverride {
            scope: scope.to_string(),
            runner: runner.to_string(),
            model: None,
            args: Vec::new(),
            expires_at: None,
            set_by: set_by.to_string(),
            reason: String::new(),
            created_at: "2026-01-01T00:00:00+00:00".to_string(),
            source_turn_id: None,
            activated_at: Some("2026-01-01T00:00:00+00:00".to_string()),
            pending_ttl_seconds: None,
        }
    }

    #[test]
    fn scope_validation_and_precedence_order() {
        for s in [
            "director",
            "default",
            "lead",
            "coder",
            "code-reviewer",
            "reconciler",
        ] {
            assert!(valid_override_scope(s), "{s}");
        }
        for s in ["", "lead:foo", "bogus", "Director"] {
            assert!(!valid_override_scope(s), "{s}");
            assert!(validate_override_scope(s).is_err());
        }
        assert_eq!(scopes_for_role("director"), vec!["director"]);
        assert_eq!(scopes_for_role("coder"), vec!["coder", "default"]);
        assert_eq!(scopes_for_role("lead"), vec!["lead", "default"]);
    }

    #[test]
    fn override_replaces_runner_model_and_args_wholesale() {
        let cfg = ResolvedRoleRunner {
            runner: "claude".into(),
            model: Some("m1".into()),
            args: vec!["--x".into()],
        };
        let o = ovr("coder", "codex", "director");
        let (eff, src) = apply_override(&cfg, Some(&o));
        assert_eq!(eff.runner, "codex");
        assert_eq!(eff.model, None);
        assert!(eff.args.is_empty());
        assert_eq!(
            src,
            RunnerSource::Override {
                scope: "coder".into(),
                set_by: "director".into()
            }
        );
        let (eff, src) = apply_override(&cfg, None);
        assert_eq!(eff, cfg);
        assert_eq!(src, RunnerSource::Config);
    }

    #[test]
    fn director_fallback_detection_requires_system_director_row() {
        let mk = |o: Option<RunnerOverride>| EffectiveRunner {
            runner: ResolvedRoleRunner {
                runner: "x".into(),
                model: None,
                args: vec![],
            },
            source: RunnerSource::Config,
            selected_override: o,
            scope_rev: 0,
        };
        assert!(mk(Some(ovr("director", "codex", "system"))).is_director_fallback());
        assert!(!mk(Some(ovr("director", "codex", "user"))).is_director_fallback());
        assert!(!mk(Some(ovr("lead", "codex", "system"))).is_director_fallback());
        assert!(!mk(None).is_director_fallback());
    }

    #[test]
    fn override_lines_render_expiry_and_pending_state() {
        let now = DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00")
            .unwrap()
            .with_timezone(&Utc);
        let mut o = ovr("coder", "codex", "director");
        o.model = Some("gpt".into());
        o.expires_at = Some("2026-01-01T00:42:00+00:00".into());
        o.reason = "quota".into();
        assert_eq!(
            format_override_line(&o, now),
            "coder → codex (model gpt) by director, expires in 42m — quota"
        );
        o.expires_at = None;
        assert!(format_override_line(&o, now).contains("no expiry"));
        let mut p = ovr("director", "codex", "system");
        p.activated_at = None;
        p.pending_ttl_seconds = Some(1800);
        assert_eq!(
            format_override_line(&p, now),
            "director → codex (system, pending — cooldown 30m starts at first fallback launch)"
        );
        assert_eq!(format_duration_short(3 * 3600 + 5 * 60), "3h05m");
    }

    #[test]
    fn countdowns_round_up_to_the_displayed_unit() {
        let now = DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00")
            .unwrap()
            .with_timezone(&Utc);
        let at = |d: chrono::TimeDelta| (now + d).to_rfc3339();
        let ms = chrono::TimeDelta::milliseconds;
        let mut o = ovr("coder", "codex", "director");

        o.expires_at = Some(at(chrono::TimeDelta::minutes(30) - ms(500)));
        assert_eq!(describe_override_expiry(&o, now), "expires in 30m");
        assert_eq!(
            compact_overrides_summary(&[o.clone()], now).unwrap(),
            "coder→codex 30m"
        );
        o.expires_at = Some(at(ms(1500)));
        assert_eq!(describe_override_expiry(&o, now), "expires in 2s");
        o.expires_at = Some(at(chrono::TimeDelta::microseconds(1)));
        assert_eq!(describe_override_expiry(&o, now), "expires in 1s");
        assert_eq!(
            compact_overrides_summary(&[o.clone()], now).unwrap(),
            "coder→codex 1s"
        );
        o.expires_at = Some(at(chrono::TimeDelta::seconds(3599) + ms(1)));
        assert_eq!(describe_override_expiry(&o, now), "expires in 1h00m");

        for past in [
            chrono::TimeDelta::zero(),
            -ms(1),
            -chrono::TimeDelta::minutes(5),
        ] {
            o.expires_at = Some(at(past));
            assert_eq!(describe_override_expiry(&o, now), "expired");
            assert_eq!(
                compact_overrides_summary(&[o.clone()], now).unwrap(),
                "coder→codex expired"
            );
        }

        let mut hold = DirectorFallbackHold {
            until: at(chrono::TimeDelta::minutes(30) - ms(500)),
            timer_id: None,
        };
        assert!(
            format_hold_line(&hold, now).ends_with(", retry in 30m"),
            "{}",
            format_hold_line(&hold, now)
        );
        hold.until = at(-ms(1));
        assert!(!format_hold_line(&hold, now).contains("retry in"));
    }

    #[test]
    fn compact_summary_and_hold_line_render_pending_system_and_expiring_rows() {
        let now = DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(compact_overrides_summary(&[], now), None);
        let mut coder = ovr("coder", "codex", "director");
        coder.expires_at = Some("2026-01-01T00:42:00+00:00".into());
        let mut pending = ovr("director", "codex", "system");
        pending.activated_at = None;
        pending.pending_ttl_seconds = Some(1800);
        let mut active_sys = ovr("director", "codex", "system");
        active_sys.expires_at = Some("2026-01-01T00:28:00+00:00".into());
        assert_eq!(
            compact_overrides_summary(&[coder.clone(), pending.clone()], now).unwrap(),
            "coder→codex 42m · director→codex (system, pending)"
        );
        assert_eq!(
            compact_overrides_summary(&[active_sys], now).unwrap(),
            "director→codex (system) 28m"
        );
        assert_eq!(
            format_override_line(&pending, now),
            "director → codex (system, pending — cooldown 30m starts at first fallback launch)"
        );

        let hold = DirectorFallbackHold::from_lease(&Lease {
            resource: DIRECTOR_FALLBACK_HOLD_LEASE.into(),
            holder: "timer:tmr_1".into(),
            expires_at: "2026-01-01T00:30:00+00:00".into(),
            acquired_at: "2026-01-01T00:00:00+00:00".into(),
        });
        assert_eq!(hold.timer_id.as_deref(), Some("tmr_1"));
        assert_eq!(
            format_hold_line(&hold, now),
            "Director fallback hold until 2026-01-01T00:30:00+00:00 (timer tmr_1), retry in 30m"
        );
    }
}
