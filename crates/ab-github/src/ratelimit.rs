//! Primary and secondary rate-limit cooldown tracking.
//!
//! The tracker never sees upstream free text: the client passes structured
//! hints computed from the raw response, and the tracker stores only enums,
//! numbers and sanitized snapshots. The tracker never sleeps; it reports
//! transitions and adapters decide how to pause.

use std::collections::BTreeMap;
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::sanitize::{SafeResource, Sanitizer};

/// Fallback when `Retry-After` is present but not integer seconds.
const RETRY_AFTER_FALLBACK: Duration = Duration::from_secs(60);
/// Fallback when a GraphQL `RATE_LIMITED` response carries no usable reset.
const GRAPHQL_FALLBACK: Duration = Duration::from_secs(60);
const SECONDARY_BASE: Duration = Duration::from_secs(60);
const SECONDARY_CAP: Duration = Duration::from_secs(15 * 60);
/// Minimum primary cooldown when `reset` is already in the past.
const MIN_PRIMARY: Duration = Duration::from_secs(1);

/// Sanitized `X-RateLimit-*` / `Retry-After` header values from one response.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RateLimitSnapshot {
    pub limit: Option<u64>,
    pub remaining: Option<u64>,
    pub used: Option<u64>,
    pub reset: Option<SystemTime>,
    pub resource: Option<SafeResource>,
    pub retry_after: Option<Duration>,
}

impl RateLimitSnapshot {
    /// Parses headers (lowercased names). Every raw value passes the secret
    /// check before it is parsed; tainted values become `None`.
    pub(crate) fn from_headers(headers: &[(String, String)], s: &Sanitizer) -> Self {
        let get = |name: &str| {
            headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        };
        let num = |name: &str| get(name).and_then(|v| s.number(v));
        Self {
            limit: num("x-ratelimit-limit"),
            remaining: num("x-ratelimit-remaining"),
            used: num("x-ratelimit-used"),
            // An unrepresentable reset is invalid metadata and is dropped.
            reset: num("x-ratelimit-reset")
                .and_then(|secs| UNIX_EPOCH.checked_add(Duration::from_secs(secs))),
            resource: get("x-ratelimit-resource").and_then(|v| SafeResource::parse(v.trim(), s)),
            retry_after: num("retry-after").map(Duration::from_secs),
        }
    }

    /// Drops a `Retry-After` that cannot be added to `now` (it would overflow
    /// `SystemTime`), so it is treated exactly like a malformed or tainted
    /// value: header present, value unusable, 60s fallback.
    pub(crate) fn without_unusable_retry_after(mut self, now: SystemTime) -> Self {
        if self
            .retry_after
            .is_some_and(|d| now.checked_add(d).is_none())
        {
            self.retry_after = None;
        }
        self
    }
}

/// A rate-limit scope. Primary cooldowns are per scope; secondary cooldowns
/// are global ([`RateScope::Secondary`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RateScope {
    Core,
    Search,
    GraphQl,
    Secondary,
    Other(SafeResource),
}

impl RateScope {
    fn from_resource(resource: &SafeResource) -> Self {
        match resource.as_str() {
            "core" => Self::Core,
            "search" => Self::Search,
            "graphql" => Self::GraphQl,
            _ => Self::Other(resource.clone()),
        }
    }

    /// Derives the fallback scope from a request path.
    pub(crate) fn from_path(path: &str) -> Self {
        if path == "/graphql" {
            Self::GraphQl
        } else if path.starts_with("/search/") {
            Self::Search
        } else {
            Self::Core
        }
    }
}

impl fmt::Display for RateScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Core => f.write_str("core"),
            Self::Search => f.write_str("search"),
            Self::GraphQl => f.write_str("graphql"),
            Self::Secondary => f.write_str("secondary"),
            Self::Other(r) => f.write_str(r.as_str()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateLimitKind {
    Primary,
    Secondary,
}

impl fmt::Display for RateLimitKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Primary => "primary",
            Self::Secondary => "secondary",
        })
    }
}

/// Structured reason a cooldown was opened (no upstream text).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CooldownCause {
    /// `Retry-After` header; `secs` is `None` when the value was not integer
    /// seconds and the 60s fallback applied.
    RetryAfter {
        secs: Option<u64>,
    },
    PrimaryExhausted,
    SecondaryMessage,
    Bare429 {
        strikes: u32,
    },
    PreemptiveZeroRemaining,
    GraphQlRateLimited,
}

impl fmt::Display for CooldownCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RetryAfter { secs: Some(s) } => write!(f, "Retry-After {s}s"),
            Self::RetryAfter { secs: None } => {
                f.write_str("Retry-After (unparseable, 60s fallback)")
            }
            Self::PrimaryExhausted => f.write_str("primary quota exhausted"),
            Self::SecondaryMessage => f.write_str("secondary rate limit response"),
            Self::Bare429 { strikes } => write!(f, "HTTP 429 (strike {strikes})"),
            Self::PreemptiveZeroRemaining => f.write_str("remaining quota is zero"),
            Self::GraphQlRateLimited => f.write_str("GraphQL RATE_LIMITED"),
        }
    }
}

/// An active (or just-opened) cooldown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cooldown {
    pub scope: RateScope,
    pub kind: RateLimitKind,
    pub until: SystemTime,
    pub cause: CooldownCause,
    /// The sanitized snapshot of the response that opened or last extended it.
    pub trigger: Option<RateLimitSnapshot>,
}

impl Cooldown {
    pub fn retry_after(&self, now: SystemTime) -> Duration {
        self.until.duration_since(now).unwrap_or_default()
    }
}

fn epoch_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Writes "GitHub {kind} rate limit on `{scope}`", or "GitHub {kind} rate
/// limit (global)" for the global secondary bucket, whose scope name would
/// only repeat the kind.
fn write_limit(f: &mut fmt::Formatter<'_>, kind: RateLimitKind, scope: &RateScope) -> fmt::Result {
    match scope {
        RateScope::Secondary => write!(f, "GitHub {kind} rate limit (global)"),
        _ => write!(f, "GitHub {kind} rate limit on `{scope}`"),
    }
}

impl fmt::Display for Cooldown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_limit(f, self.kind, &self.scope)?;
        write!(
            f,
            " until {} (epoch seconds): {}",
            epoch_secs(self.until),
            self.cause
        )
    }
}

/// Cooldown state changes, queued for adapters' diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RateLimitTransition {
    Entered(Cooldown),
    Extended(Cooldown),
    Cleared {
        scope: RateScope,
        kind: RateLimitKind,
    },
}

impl fmt::Display for RateLimitTransition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Entered(c) => write!(f, "entered {c}"),
            Self::Extended(c) => write!(f, "extended {c}"),
            Self::Cleared { scope, kind } => {
                f.write_str("cleared ")?;
                write_limit(f, *kind, scope)
            }
        }
    }
}

/// Structured, text-free classification inputs computed by the client from
/// the raw response before it is discarded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ObserveHints {
    /// The raw body mentions "secondary rate limit" or "abuse".
    pub secondary_message: bool,
    /// A `Retry-After` header was present (even if unparseable or tainted).
    pub retry_after_present: bool,
    /// A GraphQL response carried an error with `type == "RATE_LIMITED"`.
    pub graphql_rate_limited: bool,
}

/// Result of observing one response.
#[derive(Clone, Debug, Default)]
pub struct Observation {
    pub transitions: Vec<RateLimitTransition>,
    /// The (merged) cooldown when this response itself was rate-limited.
    pub limited: Option<Cooldown>,
}

/// Per-scope primary and global secondary cooldown state.
#[derive(Clone, Debug, Default)]
pub struct RateLimitTracker {
    active: BTreeMap<RateScope, Cooldown>,
    strikes: u32,
}

impl RateLimitTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Classifies one response (rules 1–5) and updates cooldowns.
    ///
    /// A `Retry-After` too large to add to `now` is treated as unusable (60s
    /// fallback, `secs: None`, and absent from the trigger snapshot), like a
    /// malformed one; it never panics.
    pub fn observe(
        &mut self,
        now: SystemTime,
        scope_hint: RateScope,
        status: u16,
        snapshot: &RateLimitSnapshot,
        hints: ObserveHints,
    ) -> Observation {
        let snapshot = &snapshot.clone().without_unusable_retry_after(now);
        let scope = snapshot
            .resource
            .as_ref()
            .map(RateScope::from_resource)
            .unwrap_or(scope_hint);
        let primary_until = |reset: SystemTime| reset.max(now + MIN_PRIMARY);
        let limited = matches!(status, 403 | 429);

        let opened = if limited && hints.retry_after_present {
            // Rule 1.
            // `retry_after` is `None` or representable after normalization.
            let usable = snapshot
                .retry_after
                .and_then(|d| now.checked_add(d).map(|until| (d.as_secs(), until)));
            let (secs, until) = match usable {
                Some((secs, until)) => (Some(secs), until),
                None => (None, now + RETRY_AFTER_FALLBACK),
            };
            Some((
                RateScope::Secondary,
                RateLimitKind::Secondary,
                until,
                CooldownCause::RetryAfter { secs },
            ))
        } else if limited && snapshot.remaining == Some(0) && snapshot.reset.is_some() {
            // Rule 2.
            let until = primary_until(snapshot.reset.expect("checked"));
            Some((
                scope.clone(),
                RateLimitKind::Primary,
                until,
                CooldownCause::PrimaryExhausted,
            ))
        } else if limited && (hints.secondary_message || status == 429) {
            // Rule 3.
            let factor = 1u32.checked_shl(self.strikes).unwrap_or(u32::MAX);
            let wait = SECONDARY_BASE.saturating_mul(factor).min(SECONDARY_CAP);
            self.strikes = self.strikes.saturating_add(1);
            let cause = if hints.secondary_message {
                CooldownCause::SecondaryMessage
            } else {
                CooldownCause::Bare429 {
                    strikes: self.strikes,
                }
            };
            Some((
                RateScope::Secondary,
                RateLimitKind::Secondary,
                now + wait,
                cause,
            ))
        } else if hints.graphql_rate_limited {
            let until = snapshot
                .reset
                .map(primary_until)
                .unwrap_or(now + GRAPHQL_FALLBACK);
            Some((
                RateScope::GraphQl,
                RateLimitKind::Primary,
                until,
                CooldownCause::GraphQlRateLimited,
            ))
        } else {
            None
        };

        let mut obs = Observation::default();
        if let Some((scope, kind, until, cause)) = opened {
            let cooldown = Cooldown {
                scope,
                kind,
                until,
                cause,
                trigger: Some(snapshot.clone()),
            };
            obs.limited = Some(self.install(now, cooldown, &mut obs.transitions));
            return obs;
        }

        // Rule 5: a 403 matching none of the above is a plain permission error.
        if (200..300).contains(&status) || status == 304 {
            self.strikes = 0;
            // Rule 4: pre-emptive cooldown; the successful response stays Ok.
            if snapshot.remaining == Some(0)
                && let Some(reset) = snapshot.reset
                && reset > now
            {
                let cooldown = Cooldown {
                    scope,
                    kind: RateLimitKind::Primary,
                    until: reset,
                    cause: CooldownCause::PreemptiveZeroRemaining,
                    trigger: Some(snapshot.clone()),
                };
                self.install(now, cooldown, &mut obs.transitions);
            }
        }
        obs
    }

    fn install(
        &mut self,
        now: SystemTime,
        new: Cooldown,
        out: &mut Vec<RateLimitTransition>,
    ) -> Cooldown {
        match self.active.get_mut(&new.scope) {
            Some(existing) if existing.until > now => {
                if new.until > existing.until {
                    *existing = new;
                    out.push(RateLimitTransition::Extended(existing.clone()));
                }
                existing.clone()
            }
            Some(expired) => {
                out.push(RateLimitTransition::Cleared {
                    scope: expired.scope.clone(),
                    kind: expired.kind,
                });
                *expired = new;
                out.push(RateLimitTransition::Entered(expired.clone()));
                expired.clone()
            }
            None => {
                out.push(RateLimitTransition::Entered(new.clone()));
                self.active.insert(new.scope.clone(), new.clone());
                new
            }
        }
    }

    /// Clears every expired cooldown exactly once.
    pub fn sweep(&mut self, now: SystemTime) -> Vec<RateLimitTransition> {
        let expired: Vec<RateScope> = self
            .active
            .iter()
            .filter(|(_, c)| c.until <= now)
            .map(|(s, _)| s.clone())
            .collect();
        expired
            .into_iter()
            .filter_map(|scope| self.active.remove(&scope))
            .map(|c| RateLimitTransition::Cleared {
                scope: c.scope,
                kind: c.kind,
            })
            .collect()
    }

    /// Checks the global secondary cooldown and the requested scope's primary
    /// cooldown. When both are active, returns the one ending later.
    pub fn check(&self, now: SystemTime, scope: &RateScope) -> Result<(), Box<Cooldown>> {
        let blocking = [&RateScope::Secondary, scope]
            .into_iter()
            .filter_map(|s| self.active.get(s))
            .filter(|c| c.until > now)
            .max_by_key(|c| c.until);
        match blocking {
            Some(c) => Err(Box::new(c.clone())),
            None => Ok(()),
        }
    }

    /// The active cooldown ending latest, if any.
    pub fn latest_active(&self, now: SystemTime) -> Option<Cooldown> {
        self.active
            .values()
            .filter(|c| c.until > now)
            .max_by_key(|c| c.until)
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    }

    fn snap(remaining: Option<u64>, reset_in: Option<i64>) -> RateLimitSnapshot {
        RateLimitSnapshot {
            limit: Some(5000),
            remaining,
            used: None,
            reset: reset_in.map(|d| {
                if d >= 0 {
                    t0() + Duration::from_secs(d as u64)
                } else {
                    t0() - Duration::from_secs((-d) as u64)
                }
            }),
            resource: None,
            retry_after: None,
        }
    }

    fn retry(secs: Option<u64>) -> (RateLimitSnapshot, ObserveHints) {
        let mut s = snap(None, None);
        s.retry_after = secs.map(Duration::from_secs);
        (
            s,
            ObserveHints {
                retry_after_present: true,
                ..Default::default()
            },
        )
    }

    #[test]
    fn snapshot_header_parsing() {
        let s = Sanitizer::for_test(&[]);
        let headers: Vec<(String, String)> = [
            ("x-ratelimit-limit", "5000"),
            ("x-ratelimit-remaining", "4999"),
            ("x-ratelimit-used", "1"),
            ("x-ratelimit-reset", "1700000060"),
            ("x-ratelimit-resource", "core"),
            ("retry-after", "30"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let snap = RateLimitSnapshot::from_headers(&headers, &s);
        assert_eq!(snap.limit, Some(5000));
        assert_eq!(snap.remaining, Some(4999));
        assert_eq!(snap.used, Some(1));
        assert_eq!(snap.reset, Some(t0() + Duration::from_secs(60)));
        assert_eq!(snap.resource.unwrap().as_str(), "core");
        assert_eq!(snap.retry_after, Some(Duration::from_secs(30)));

        let garbage: Vec<(String, String)> = vec![
            ("x-ratelimit-limit".into(), "lots".into()),
            ("retry-after".into(), "Wed, 21 Oct 2015 07:28:00 GMT".into()),
            ("x-ratelimit-resource".into(), "Not Valid".into()),
        ];
        let snap = RateLimitSnapshot::from_headers(&garbage, &s);
        assert_eq!(snap, RateLimitSnapshot::default());
    }

    #[test]
    fn rule1_retry_after_is_secondary() {
        let mut tr = RateLimitTracker::new();
        let (s, h) = retry(Some(30));
        let obs = tr.observe(t0(), RateScope::Core, 429, &s, h);
        let c = obs.limited.unwrap();
        assert_eq!(c.kind, RateLimitKind::Secondary);
        assert_eq!(c.scope, RateScope::Secondary);
        assert_eq!(c.until, t0() + Duration::from_secs(30));
        assert_eq!(c.cause, CooldownCause::RetryAfter { secs: Some(30) });
        assert!(matches!(
            obs.transitions[..],
            [RateLimitTransition::Entered(_)]
        ));
    }

    #[test]
    fn rule1_http_date_or_garbage_falls_back_to_60s() {
        let mut tr = RateLimitTracker::new();
        let (s, h) = retry(None);
        let c = tr
            .observe(t0(), RateScope::Core, 403, &s, h)
            .limited
            .unwrap();
        assert_eq!(c.until, t0() + Duration::from_secs(60));
        assert_eq!(c.cause, CooldownCause::RetryAfter { secs: None });
    }

    #[test]
    fn oversized_reset_header_is_dropped() {
        let s = Sanitizer::for_test(&[]);
        let headers: Vec<(String, String)> = [
            ("x-ratelimit-reset", "18446744073709551615"),
            ("x-ratelimit-remaining", "0"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let snap = RateLimitSnapshot::from_headers(&headers, &s);
        assert_eq!(snap.reset, None);
        assert_eq!(snap.remaining, Some(0));
    }

    #[test]
    fn oversized_retry_after_duration_falls_back_to_60s() {
        let mut tr = RateLimitTracker::new();
        for d in [Duration::MAX, Duration::from_secs(u64::MAX)] {
            let (mut s, h) = retry(None);
            s.retry_after = Some(d);
            let c = tr
                .observe(t0(), RateScope::Core, 429, &s, h)
                .limited
                .unwrap();
            assert_eq!(c.scope, RateScope::Secondary);
            assert_eq!(c.kind, RateLimitKind::Secondary);
            assert_eq!(c.until, t0() + Duration::from_secs(60));
            assert_eq!(c.cause, CooldownCause::RetryAfter { secs: None });
            assert_eq!(c.trigger.unwrap().retry_after, None);
        }
        // The tracker remains usable: the cooldown is checkable, expires,
        // clears once, and a later representable Retry-After is honored.
        assert!(tr.check(t0(), &RateScope::Core).is_err());
        let later = t0() + Duration::from_secs(60);
        assert!(tr.check(later, &RateScope::Core).is_ok());
        assert_eq!(tr.sweep(later).len(), 1);
        let (s, h) = retry(Some(30));
        let c = tr
            .observe(later, RateScope::Core, 429, &s, h)
            .limited
            .unwrap();
        assert_eq!(c.until, later + Duration::from_secs(30));
        assert_eq!(c.cause, CooldownCause::RetryAfter { secs: Some(30) });
    }

    #[test]
    fn representable_but_huge_retry_after_never_panics() {
        // A far-future but representable Retry-After is honored, not dropped.
        let mut tr = RateLimitTracker::new();
        let (mut s, h) = retry(None);
        let big = Duration::from_secs(10_000_000_000);
        s.retry_after = Some(big);
        let c = tr
            .observe(t0(), RateScope::Core, 429, &s, h)
            .limited
            .unwrap();
        assert_eq!(c.until, t0() + big);
        assert_eq!(
            c.cause,
            CooldownCause::RetryAfter {
                secs: Some(10_000_000_000)
            }
        );
    }

    #[test]
    fn rule2_primary_exhausted_until_reset() {
        let mut tr = RateLimitTracker::new();
        let c = tr
            .observe(
                t0(),
                RateScope::Core,
                403,
                &snap(Some(0), Some(120)),
                ObserveHints::default(),
            )
            .limited
            .unwrap();
        assert_eq!(c.kind, RateLimitKind::Primary);
        assert_eq!(c.scope, RateScope::Core);
        assert_eq!(c.until, t0() + Duration::from_secs(120));
        assert_eq!(c.cause, CooldownCause::PrimaryExhausted);

        // reset in the past -> now + 1s, never zero.
        let mut tr = RateLimitTracker::new();
        let c = tr
            .observe(
                t0(),
                RateScope::Core,
                429,
                &snap(Some(0), Some(-5)),
                ObserveHints::default(),
            )
            .limited
            .unwrap();
        assert_eq!(c.until, t0() + Duration::from_secs(1));
    }

    #[test]
    fn rule3_secondary_backoff_and_reset() {
        let mut tr = RateLimitTracker::new();
        let hints = ObserveHints {
            secondary_message: true,
            ..Default::default()
        };
        let mut now = t0();
        let mut waits = vec![];
        for _ in 0..7 {
            let c = tr
                .observe(now, RateScope::Core, 403, &snap(None, None), hints)
                .limited
                .unwrap();
            assert_eq!(c.cause, CooldownCause::SecondaryMessage);
            waits.push(c.until.duration_since(now).unwrap().as_secs());
            now = c.until + Duration::from_secs(1);
            tr.sweep(now);
        }
        assert_eq!(waits, [60, 120, 240, 480, 900, 900, 900]);

        // Success resets strikes.
        tr.observe(
            now,
            RateScope::Core,
            200,
            &snap(Some(10), Some(100_000)),
            ObserveHints::default(),
        );
        let c = tr
            .observe(
                now,
                RateScope::Core,
                429,
                &snap(None, None),
                ObserveHints::default(),
            )
            .limited
            .unwrap();
        assert_eq!(c.until, now + Duration::from_secs(60));
        assert_eq!(c.cause, CooldownCause::Bare429 { strikes: 1 });
    }

    #[test]
    fn rule4_preemptive_primary_on_success() {
        let mut tr = RateLimitTracker::new();
        let obs = tr.observe(
            t0(),
            RateScope::Search,
            200,
            &snap(Some(0), Some(30)),
            ObserveHints::default(),
        );
        assert!(obs.limited.is_none(), "a last-quota success stays Ok");
        match &obs.transitions[..] {
            [RateLimitTransition::Entered(c)] => {
                assert_eq!(c.cause, CooldownCause::PreemptiveZeroRemaining);
                assert_eq!(c.scope, RateScope::Search);
            }
            other => panic!("{other:?}"),
        }
        assert!(tr.check(t0(), &RateScope::Search).is_err());
        assert!(tr.check(t0(), &RateScope::Core).is_ok());

        // reset already passed: no cooldown.
        let mut tr = RateLimitTracker::new();
        let obs = tr.observe(
            t0(),
            RateScope::Core,
            304,
            &snap(Some(0), Some(0)),
            ObserveHints::default(),
        );
        assert!(obs.transitions.is_empty());
    }

    #[test]
    fn rule5_plain_403_is_not_rate_limited() {
        let mut tr = RateLimitTracker::new();
        for s in [
            snap(None, None),
            snap(Some(10), Some(60)),
            snap(Some(0), None),
        ] {
            let obs = tr.observe(t0(), RateScope::Core, 403, &s, ObserveHints::default());
            assert!(obs.limited.is_none());
            assert!(obs.transitions.is_empty());
        }
        let obs = tr.observe(
            t0(),
            RateScope::Core,
            500,
            &snap(None, None),
            ObserveHints::default(),
        );
        assert!(obs.limited.is_none());
    }

    #[test]
    fn graphql_rate_limited_uses_graphql_scope() {
        let mut tr = RateLimitTracker::new();
        let hints = ObserveHints {
            graphql_rate_limited: true,
            ..Default::default()
        };
        let c = tr
            .observe(
                t0(),
                RateScope::GraphQl,
                200,
                &snap(Some(0), Some(90)),
                hints,
            )
            .limited
            .unwrap();
        assert_eq!(c.scope, RateScope::GraphQl);
        assert_eq!(c.kind, RateLimitKind::Primary);
        assert_eq!(c.until, t0() + Duration::from_secs(90));
        assert!(tr.check(t0(), &RateScope::Core).is_ok());
        let c = RateLimitTracker::new()
            .observe(t0(), RateScope::GraphQl, 200, &snap(None, None), hints)
            .limited
            .unwrap();
        assert_eq!(c.until, t0() + Duration::from_secs(60));
    }

    #[test]
    fn transitions_entered_extended_cleared_once() {
        let mut tr = RateLimitTracker::new();
        let h = ObserveHints::default();
        let obs = tr.observe(t0(), RateScope::Core, 403, &snap(Some(0), Some(60)), h);
        assert!(matches!(
            obs.transitions[..],
            [RateLimitTransition::Entered(_)]
        ));
        let obs = tr.observe(t0(), RateScope::Core, 403, &snap(Some(0), Some(120)), h);
        assert!(matches!(
            obs.transitions[..],
            [RateLimitTransition::Extended(_)]
        ));
        assert_eq!(obs.limited.unwrap().until, t0() + Duration::from_secs(120));
        // Earlier until never shortens; no event.
        let obs = tr.observe(t0(), RateScope::Core, 403, &snap(Some(0), Some(30)), h);
        assert!(obs.transitions.is_empty());
        assert_eq!(obs.limited.unwrap().until, t0() + Duration::from_secs(120));

        assert!(tr.sweep(t0() + Duration::from_secs(119)).is_empty());
        let cleared = tr.sweep(t0() + Duration::from_secs(120));
        assert_eq!(
            cleared,
            [RateLimitTransition::Cleared {
                scope: RateScope::Core,
                kind: RateLimitKind::Primary
            }]
        );
        assert!(tr.sweep(t0() + Duration::from_secs(500)).is_empty());
    }

    #[test]
    fn check_consults_secondary_and_requested_scope() {
        let mut tr = RateLimitTracker::new();
        tr.observe(
            t0(),
            RateScope::Core,
            403,
            &snap(Some(0), Some(300)),
            ObserveHints::default(),
        );
        let (s, h) = retry(Some(100));
        tr.observe(t0(), RateScope::Core, 429, &s, h);
        let c = tr.check(t0(), &RateScope::Core).unwrap_err();
        assert_eq!(c.scope, RateScope::Core, "later of the two wins");
        let c = tr.check(t0(), &RateScope::GraphQl).unwrap_err();
        assert_eq!(c.scope, RateScope::Secondary);
        assert!(
            tr.check(t0() + Duration::from_secs(100), &RateScope::GraphQl)
                .is_ok()
        );
        assert_eq!(tr.latest_active(t0()).unwrap().scope, RateScope::Core);
    }

    #[test]
    fn sweep_clears_multiple_scopes_exactly_once() {
        let mut tr = RateLimitTracker::new();
        tr.observe(
            t0(),
            RateScope::Core,
            403,
            &snap(Some(0), Some(60)),
            ObserveHints::default(),
        );
        tr.observe(
            t0(),
            RateScope::GraphQl,
            403,
            &snap(Some(0), Some(60)),
            ObserveHints::default(),
        );
        assert_eq!(tr.sweep(t0() + Duration::from_secs(60)).len(), 2);
        assert!(tr.sweep(t0() + Duration::from_secs(61)).is_empty());
    }

    #[test]
    fn repeated_429_never_enters_twice() {
        let mut tr = RateLimitTracker::new();
        let (s, h) = retry(Some(30));
        let a = tr.observe(t0(), RateScope::Core, 429, &s, h).transitions;
        let b = tr.observe(t0(), RateScope::Core, 429, &s, h).transitions;
        let entered = a
            .iter()
            .chain(&b)
            .filter(|t| matches!(t, RateLimitTransition::Entered(_)))
            .count();
        assert_eq!(entered, 1);
    }

    #[test]
    fn resource_header_overrides_scope_hint() {
        let mut tr = RateLimitTracker::new();
        let mut s = snap(Some(0), Some(60));
        s.resource = SafeResource::parse("search", &Sanitizer::for_test(&[]));
        let c = tr
            .observe(t0(), RateScope::Core, 403, &s, ObserveHints::default())
            .limited
            .unwrap();
        assert_eq!(c.scope, RateScope::Search);
        let mut s = snap(Some(0), Some(60));
        s.resource = SafeResource::parse("code_scanning", &Sanitizer::for_test(&[]));
        let c = tr
            .observe(t0(), RateScope::Core, 403, &s, ObserveHints::default())
            .limited
            .unwrap();
        assert_eq!(c.scope.to_string(), "code_scanning");
    }

    #[test]
    fn display_is_structured() {
        let c = Cooldown {
            scope: RateScope::Core,
            kind: RateLimitKind::Primary,
            until: t0(),
            cause: CooldownCause::PrimaryExhausted,
            trigger: None,
        };
        assert_eq!(
            RateLimitTransition::Entered(c).to_string(),
            "entered GitHub primary rate limit on `core` until 1700000000 (epoch seconds): primary quota exhausted"
        );
        assert_eq!(
            RateLimitTransition::Cleared {
                scope: RateScope::Core,
                kind: RateLimitKind::Primary,
            }
            .to_string(),
            "cleared GitHub primary rate limit on `core`"
        );
    }

    #[test]
    fn display_secondary_omits_redundant_scope() {
        let c = Cooldown {
            scope: RateScope::Secondary,
            kind: RateLimitKind::Secondary,
            until: t0() + Duration::from_secs(60),
            cause: CooldownCause::SecondaryMessage,
            trigger: None,
        };
        let entered = RateLimitTransition::Entered(c).to_string();
        assert_eq!(
            entered,
            "entered GitHub secondary rate limit (global) until 1700000060 (epoch seconds): secondary rate limit response"
        );
        let cleared = RateLimitTransition::Cleared {
            scope: RateScope::Secondary,
            kind: RateLimitKind::Secondary,
        }
        .to_string();
        assert_eq!(cleared, "cleared GitHub secondary rate limit (global)");
        for s in [&entered, &cleared] {
            assert!(!s.contains("on `secondary`"), "{s}");
        }
    }
}
