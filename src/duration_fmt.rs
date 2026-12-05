//! Compact human durations shared by countdowns, notices, and reconciliation.
//!
//! Countdowns ([`format_duration_short`] over [`secs_until_ceil`]) round **up** to the displayed
//! unit so an active countdown never under-reports and never shows `0s`/`0m`. Elapsed times
//! ([`format_elapsed_ms`]) truncate: they report time that has actually passed.

use chrono::{DateTime, TimeDelta, Utc};

/// Compact countdown (`45s`, `42m`, `3h05m`, `2d04h`), rounded **up** to the displayed unit with
/// carry across units (3599s → `1h00m`, 86399s → `1d00h`). Exact multiples are unchanged
/// (1800s → `30m`). Negative values render as `0s`.
pub fn format_duration_short(secs: i64) -> String {
    let secs = secs.max(0);
    if secs < 60 {
        return format!("{secs}s");
    }
    let mins = ceil_div(secs, 60);
    if mins < 60 {
        return format!("{mins}m");
    }
    if mins / 60 < 24 {
        return format!("{}h{:02}m", mins / 60, mins % 60);
    }
    let hours = ceil_div(secs, 3600);
    format!("{}d{:02}h", hours / 24, hours % 24)
}

fn ceil_div(n: i64, d: i64) -> i64 {
    n / d + i64::from(n % d != 0)
}

/// Whole seconds from `now` until the RFC 3339 instant `until`, rounded **up** (any positive
/// remainder, even 1ns, counts as a second). `<= 0` once `until` is reached; `None` if
/// `until` does not parse.
pub fn secs_until_ceil(until: &str, now: DateTime<Utc>) -> Option<i64> {
    let until = DateTime::parse_from_rfc3339(until)
        .ok()?
        .with_timezone(&Utc);
    let d = until - now;
    let s = d.num_seconds(); // truncates toward zero
    Some(if d - TimeDelta::seconds(s) > TimeDelta::zero() {
        s + 1
    } else {
        s
    })
}

/// Compact elapsed time, truncated: `<1s`, `3s`, `1m`, `1m30s`, `35m12s`, `1h05m`, `2d04h`.
/// Seconds are shown below one hour, minutes from one hour, hours from one day.
pub fn format_elapsed_ms(ms: i64) -> String {
    let ms = ms.max(0);
    if ms < 1000 {
        return "<1s".to_string();
    }
    let secs = ms / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        match secs % 60 {
            0 => format!("{}m", secs / 60),
            s => format!("{}m{s:02}s", secs / 60),
        }
    } else if secs < 86_400 {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}d{:02}h", secs / 86_400, (secs % 86_400) / 3600)
    }
}

/// Wall-clock milliseconds from the RFC 3339 `started_at` to `ended`: `0` if `started_at` does
/// not parse or is after `ended`.
pub fn wall_clock_ms(started_at: &str, ended: DateTime<Utc>) -> i64 {
    DateTime::parse_from_rfc3339(started_at)
        .map(|s| (ended - s.with_timezone(&Utc)).num_milliseconds().max(0))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn duration_short_rounds_up_with_carry() {
        for (secs, want) in [
            (-5, "0s"),
            (0, "0s"),
            (1, "1s"),
            (59, "59s"),
            (60, "1m"),
            (61, "2m"),
            (1799, "30m"),
            (1800, "30m"),
            (3541, "1h00m"),
            (3599, "1h00m"),
            (3600, "1h00m"),
            (3601, "1h01m"),
            (11_041, "3h05m"),
            (11_100, "3h05m"),
            (86_340, "23h59m"),
            (86_399, "1d00h"),
            (86_400, "1d00h"),
            (89_999, "1d01h"),
            (172_799, "2d00h"),
        ] {
            assert_eq!(format_duration_short(secs), want, "{secs}s");
        }
    }

    #[test]
    fn secs_until_ceil_counts_any_positive_remainder() {
        let now = t0();
        let at = |d: TimeDelta| (now + d).to_rfc3339();
        assert_eq!(
            secs_until_ceil(&at(TimeDelta::microseconds(1)), now),
            Some(1)
        );
        assert_eq!(
            secs_until_ceil(&at(TimeDelta::nanoseconds(1)), now),
            Some(1)
        );
        assert_eq!(secs_until_ceil(&at(TimeDelta::zero()), now), Some(0));
        assert_eq!(
            secs_until_ceil(&at(TimeDelta::microseconds(-1)), now),
            Some(0)
        );
        assert_eq!(
            secs_until_ceil(&at(TimeDelta::milliseconds(-500)), now),
            Some(0)
        );
        assert_eq!(
            secs_until_ceil(&at(TimeDelta::milliseconds(1500)), now),
            Some(2)
        );
        assert_eq!(secs_until_ceil(&at(TimeDelta::seconds(2)), now), Some(2));
        assert_eq!(secs_until_ceil(&at(TimeDelta::seconds(-3)), now), Some(-3));
        assert_eq!(
            secs_until_ceil(
                &at(TimeDelta::minutes(30) - TimeDelta::milliseconds(500)),
                now
            ),
            Some(1800)
        );
        assert_eq!(secs_until_ceil("not a time", now), None);
    }

    #[test]
    fn elapsed_truncates() {
        for (ms, want) in [
            (-1, "<1s"),
            (0, "<1s"),
            (999, "<1s"),
            (3_000, "3s"),
            (3_999, "3s"),
            (59_999, "59s"),
            (60_000, "1m"),
            (61_000, "1m01s"),
            (90_000, "1m30s"),
            (1_830_000, "30m30s"),
            (2_100_000, "35m"),
            (2_112_000, "35m12s"),
            (3_600_000, "1h00m"),
            (3_900_999, "1h05m"),
            (187_200_000, "2d04h"),
        ] {
            assert_eq!(format_elapsed_ms(ms), want, "{ms}ms");
        }
    }

    #[test]
    fn wall_clock_ms_is_clamped_and_tolerates_bad_input() {
        let end = t0();
        let start = (end - TimeDelta::milliseconds(90_123)).to_rfc3339();
        assert_eq!(wall_clock_ms(&start, end), 90_123);
        assert_eq!(
            wall_clock_ms(&(end + TimeDelta::seconds(5)).to_rfc3339(), end),
            0
        );
        assert_eq!(wall_clock_ms("garbage", end), 0);
    }
}
