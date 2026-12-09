//! The Board's stored display timezone (docs/design/board.md §2 `board_settings`).
//!
//! Mission Control renders every human-facing absolute time in this zone, never the rendering
//! host's (`interface.md` §2 "Times & display timezone"). Agent-facing output (stored data,
//! `--json`, plain-text CLI that agents parse) stays UTC.

use anyhow::{Result, bail};
use chrono::{DateTime, Offset, Utc};
use chrono_tz::Tz;
use serde::Serialize;

/// `board_settings` key holding the IANA display zone name.
pub const DISPLAY_TIMEZONE_KEY: &str = "display_timezone";

/// Where the effective display zone came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ZoneSource {
    /// Seeded from the host on `ab up` / `ab ui` boot.
    Detected,
    /// Set explicitly with `ab timezone set`.
    Set,
    /// No usable stored value; rendering falls back to UTC.
    Unset,
}

impl ZoneSource {
    pub fn as_str(self) -> &'static str {
        match self {
            ZoneSource::Detected => "detected",
            ZoneSource::Set => "set",
            ZoneSource::Unset => "unset",
        }
    }

    /// Maps a stored `board_settings.source` value; unknown values read as `set`.
    pub fn from_stored(source: &str) -> Self {
        match source {
            "detected" => ZoneSource::Detected,
            _ => ZoneSource::Set,
        }
    }
}

/// The effective display zone, resolved from the Board.
#[derive(Debug, Clone, PartialEq)]
pub struct DisplayTimezone {
    pub tz: Tz,
    pub source: ZoneSource,
    pub set_by: Option<String>,
    pub updated_at: Option<String>,
}

impl DisplayTimezone {
    /// The UTC fallback used when nothing usable is stored.
    pub fn unset() -> Self {
        Self {
            tz: Tz::UTC,
            source: ZoneSource::Unset,
            set_by: None,
            updated_at: None,
        }
    }
}

/// Parses an IANA zone name case-insensitively. The returned zone's `name()` is canonical.
pub fn parse_zone(name: &str) -> Result<Tz> {
    let trimmed = name.trim();
    match Tz::from_str_insensitive(trimmed) {
        Ok(tz) if !trimmed.is_empty() => Ok(tz),
        _ => bail!(
            "unknown timezone `{trimmed}`: expected an IANA name such as `America/Toronto`, `Europe/Berlin` or `UTC`"
        ),
    }
}

/// Chooses the zone to seed: a valid IANA `TZ` (leading `:` allowed) wins, then the system zone,
/// then `UTC`. Returns the canonical name.
pub fn detect_zone(tz_env: Option<&str>, system: Option<String>) -> String {
    if let Some(raw) = tz_env {
        let candidate = raw.trim().trim_start_matches(':');
        if let Ok(tz) = parse_zone(candidate) {
            return tz.name().to_string();
        }
    }
    if let Some(sys) = system
        && let Ok(tz) = parse_zone(&sys)
    {
        return tz.name().to_string();
    }
    Tz::UTC.name().to_string()
}

/// [`detect_zone`] against the real host (`TZ`, then the system zone).
pub fn detect_host_zone() -> String {
    let tz_env = std::env::var("TZ").ok();
    detect_zone(tz_env.as_deref(), iana_time_zone::get_timezone().ok())
}

/// `±HH:MM` offset of `tz` at `now`.
pub fn utc_offset(tz: Tz, now: DateTime<Utc>) -> String {
    let secs = now.with_timezone(&tz).offset().fix().local_minus_utc();
    let sign = if secs < 0 { '-' } else { '+' };
    let abs = secs.unsigned_abs();
    format!("{sign}{:02}:{:02}", abs / 3600, (abs % 3600) / 60)
}

/// Zone abbreviation (e.g. `EST`) at `now`.
pub fn abbreviation(tz: Tz, now: DateTime<Utc>) -> String {
    now.with_timezone(&tz).format("%Z").to_string()
}

/// `2026-12-09 14:32 EST (UTC-05:00)`.
pub fn local_time_line(tz: Tz, now: DateTime<Utc>) -> String {
    let local = now.with_timezone(&tz);
    format!(
        "{} {} (UTC{})",
        local.format("%Y-%m-%d %H:%M"),
        abbreviation(tz, now),
        utc_offset(tz, now)
    )
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    #[test]
    fn parse_zone_accepts_and_canonicalizes() {
        assert_eq!(parse_zone("Europe/Berlin").unwrap().name(), "Europe/Berlin");
        assert_eq!(parse_zone("europe/berlin").unwrap().name(), "Europe/Berlin");
        assert_eq!(parse_zone(" utc ").unwrap().name(), "UTC");
    }

    #[test]
    fn parse_zone_rejects_unknown_names() {
        let err = parse_zone("Not/AZone").unwrap_err().to_string();
        assert!(err.contains("unknown timezone `Not/AZone`"), "{err}");
        assert!(err.contains("America/Toronto"), "{err}");
        assert!(parse_zone("").is_err());
        assert!(parse_zone("EST+5").is_err());
    }

    #[test]
    fn detect_zone_priority() {
        assert_eq!(
            detect_zone(Some("America/Toronto"), Some("Asia/Tokyo".into())),
            "America/Toronto"
        );
        assert_eq!(detect_zone(Some(":Europe/Berlin"), None), "Europe/Berlin");
        assert_eq!(
            detect_zone(Some("EST+5"), Some("Asia/Tokyo".into())),
            "Asia/Tokyo"
        );
        assert_eq!(
            detect_zone(Some("/usr/share/zoneinfo/Foo"), Some("Asia/Tokyo".into())),
            "Asia/Tokyo"
        );
        assert_eq!(detect_zone(None, Some("Asia/Tokyo".into())), "Asia/Tokyo");
        assert_eq!(detect_zone(Some("bogus"), Some("also bogus".into())), "UTC");
        assert_eq!(detect_zone(None, None), "UTC");
    }

    #[test]
    fn local_time_line_handles_dst() {
        let tz = parse_zone("America/Toronto").unwrap();
        let winter = Utc.with_ymd_and_hms(2026, 12, 9, 19, 32, 0).unwrap();
        assert_eq!(
            local_time_line(tz, winter),
            "2026-12-09 14:32 EST (UTC-05:00)"
        );
        let summer = Utc.with_ymd_and_hms(2026, 7, 1, 16, 5, 0).unwrap();
        assert_eq!(
            local_time_line(tz, summer),
            "2026-07-01 12:05 EDT (UTC-04:00)"
        );
        let kolkata = parse_zone("Asia/Kolkata").unwrap();
        assert_eq!(utc_offset(kolkata, winter), "+05:30");
        assert_eq!(utc_offset(Tz::UTC, winter), "+00:00");
    }
}
