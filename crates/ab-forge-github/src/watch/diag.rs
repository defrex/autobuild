//! Outage / rate-limit / auth episodes and the poll schedule (forge.md §6.2).
//!
//! Each episode is emitted once while open. A cycle with at least one
//! success and no episode-class signal closes the open episodes with a single
//! `upstream_recovered` naming them (only episodes that were emitted).

use std::time::Duration;

use ab_forge_protocol::{DiagnosticLevel, EventDiagnostic};

/// Consecutive failed cycles before `upstream_unreachable` is emitted.
pub const UNREACHABLE_THRESHOLD: u32 = 2;
/// Backoff cap while unreachable.
pub const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// Cap on a cooldown-driven delay.
pub const MAX_COOLDOWN_DELAY: Duration = Duration::from_secs(3600);
/// Minimum spacing between cycles (early wakes included).
pub const MIN_SPACING: Duration = Duration::from_secs(1);

/// The episode-class error that aborted a cycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Episode {
    Unreachable,
    RateLimited,
    Auth,
}

/// What one cycle observed.
#[derive(Clone, Debug, Default)]
pub struct CycleSignals {
    pub success: bool,
    pub error: Option<Episode>,
    /// A rate-limit `Entered`/`Extended` transition was drained.
    pub rate_transition: bool,
    /// Seconds until the active cooldown ends, if any.
    pub retry_after: Option<Duration>,
    /// Sanitized detail for the error diagnostic.
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Diag {
    pub streak: u32,
    pub unreachable: bool,
    pub rate_limited: bool,
    pub auth: bool,
}

fn diag(level: DiagnosticLevel, code: &str, message: String) -> EventDiagnostic {
    EventDiagnostic {
        level,
        code: code.into(),
        message,
    }
}

impl Diag {
    /// The next state and the diagnostics to publish. Commit the state only
    /// if publication succeeds.
    pub fn step(&self, sig: &CycleSignals) -> (Diag, Vec<EventDiagnostic>) {
        let mut d = self.clone();
        let mut out = Vec::new();
        let detail = sig
            .detail
            .as_deref()
            .map(|m| format!(": {m}"))
            .unwrap_or_default();
        if sig.error == Some(Episode::Unreachable) {
            d.streak += 1;
            if d.streak >= UNREACHABLE_THRESHOLD && !d.unreachable {
                d.unreachable = true;
                out.push(diag(
                    DiagnosticLevel::Error,
                    "upstream_unreachable",
                    format!(
                        "GitHub unreachable for {} consecutive polls; backing off{detail}",
                        d.streak
                    ),
                ));
            }
        }
        let rate = sig.error == Some(Episode::RateLimited) || sig.rate_transition;
        if rate && !d.rate_limited {
            d.rate_limited = true;
            let secs = sig
                .retry_after
                .map(|r| format!("; polling resumes in {}s", crate::error::ceil_secs(r)))
                .unwrap_or_default();
            out.push(diag(
                DiagnosticLevel::Warn,
                "rate_limited",
                format!("GitHub rate limit reached{secs}"),
            ));
        }
        if sig.error == Some(Episode::Auth) && !d.auth {
            d.auth = true;
            out.push(diag(
                DiagnosticLevel::Error,
                "auth_error",
                format!(
                    "GitHub rejected the adapter's credentials or permissions{detail}; check GITHUB_TOKEN / GH_TOKEN or `gh auth status`"
                ),
            ));
        }
        if sig.success && sig.error.is_none() && !rate {
            d.streak = 0;
            let mut closed = Vec::new();
            if d.unreachable {
                closed.push("upstream_unreachable");
            }
            if d.rate_limited {
                closed.push("rate_limited");
            }
            if d.auth {
                closed.push("auth_error");
            }
            if !closed.is_empty() {
                out.push(diag(
                    DiagnosticLevel::Info,
                    "upstream_recovered",
                    format!("GitHub polling recovered ({})", closed.join(", ")),
                ));
            }
            d.unreachable = false;
            d.rate_limited = false;
            d.auth = false;
        }
        (d, out)
    }
}

/// `(next_delay, min_delay)`: `interval` normally; doubling (capped) while
/// unreachable; at least the cooldown (capped at 1h) while rate limited.
/// Early wakes never come sooner than `min_delay`, which never bypasses an
/// active cooldown.
pub fn schedule(
    interval: Duration,
    streak: u32,
    cooldown: Option<Duration>,
) -> (Duration, Duration) {
    let next = if let Some(retry) = cooldown.filter(|c| !c.is_zero()) {
        interval.max(retry).min(MAX_COOLDOWN_DELAY.max(interval))
    } else if streak >= 1 {
        let factor = 1u32
            .checked_shl(streak.saturating_sub(1).min(16))
            .unwrap_or(u32::MAX);
        interval
            .saturating_mul(factor)
            .min(MAX_BACKOFF.max(interval))
    } else {
        interval
    };
    let min = cooldown
        .filter(|c| !c.is_zero())
        .map(|c| c.max(MIN_SPACING))
        .unwrap_or(MIN_SPACING)
        .min(next);
    (next, min)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn schedule_doubling_cap_and_cooldown_floor() {
        assert_eq!(schedule(s(30), 0, None), (s(30), s(1)));
        assert_eq!(schedule(s(30), 1, None).0, s(30));
        assert_eq!(schedule(s(30), 2, None).0, s(60));
        assert_eq!(schedule(s(30), 3, None).0, s(120));
        assert_eq!(schedule(s(30), 9, None).0, s(300));
        assert_eq!(schedule(s(30), 60, None).0, s(300));
        assert_eq!(schedule(s(600), 3, None).0, s(600), "never below interval");
        assert_eq!(schedule(s(30), 0, Some(s(120))), (s(120), s(120)));
        assert_eq!(schedule(s(30), 0, Some(s(10))), (s(30), s(10)));
        assert_eq!(schedule(s(30), 0, Some(s(9000))).0, s(3600));
        assert_eq!(schedule(s(30), 0, Some(Duration::ZERO)), (s(30), s(1)));
    }

    fn codes(v: &[EventDiagnostic]) -> Vec<&str> {
        v.iter().map(|d| d.code.as_str()).collect()
    }

    #[test]
    fn episodes_dedupe_and_recover_once() {
        let down = CycleSignals {
            error: Some(Episode::Unreachable),
            ..Default::default()
        };
        let up = CycleSignals {
            success: true,
            ..Default::default()
        };
        let d0 = Diag::default();
        let (d1, out) = d0.step(&down);
        assert!(out.is_empty(), "no diagnostic on the first failed cycle");
        let (d2, out) = d1.step(&down);
        assert_eq!(codes(&out), vec!["upstream_unreachable"]);
        let (d3, out) = d2.step(&down);
        assert!(out.is_empty(), "deduplicated");
        assert_eq!(d3.streak, 3);
        let (d4, out) = d3.step(&up);
        assert_eq!(codes(&out), vec!["upstream_recovered"]);
        assert_eq!(d4, Diag::default());
        let (_, out) = d4.step(&up);
        assert!(out.is_empty(), "one recovery only");

        // A single failed cycle then success: silent.
        let (d, _) = Diag::default().step(&down);
        let (_, out) = d.step(&up);
        assert!(out.is_empty());

        // Rate limit via transition while requests still succeed: not recovered
        // in the same cycle.
        let rl = CycleSignals {
            success: true,
            rate_transition: true,
            retry_after: Some(s(120)),
            ..Default::default()
        };
        let (d, out) = Diag::default().step(&rl);
        assert_eq!(codes(&out), vec!["rate_limited"]);
        assert!(out[0].message.contains("120s"));
        let (d, out) = d.step(&rl);
        assert!(out.is_empty());
        let (_, out) = d.step(&up);
        assert_eq!(codes(&out), vec!["upstream_recovered"]);

        // Auth is independent of an ongoing outage.
        let auth = CycleSignals {
            error: Some(Episode::Auth),
            ..Default::default()
        };
        let (d, _) = d2.step(&auth);
        let (d, out) = d.step(&auth);
        assert!(out.is_empty());
        let (_, out) = Diag {
            auth: false,
            ..d2.clone()
        }
        .step(&auth);
        assert_eq!(codes(&out), vec!["auth_error"]);
        let (_, out) = d.step(&up);
        assert_eq!(
            out[0].message,
            "GitHub polling recovered (upstream_unreachable, auth_error)"
        );
    }
}
