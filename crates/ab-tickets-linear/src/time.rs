//! Minimal UTC timestamp helpers: RFC 3339 (Linear's `DateTime`) and the
//! IMF-fixdate HTTP `Date` header, both as epoch milliseconds. No calendar
//! crate: only the proleptic Gregorian day arithmetic these need.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Days since 1970-01-01 of a civil date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The civil date of a day count since 1970-01-01.
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn num(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn valid_ymd_hms(mo: i64, d: i64, h: i64, mi: i64, s: i64) -> bool {
    (1..=12).contains(&mo)
        && (1..=31).contains(&d)
        && (0..=23).contains(&h)
        && (0..=59).contains(&mi)
        && (0..=60).contains(&s)
}

/// Parses an RFC 3339 timestamp (`2026-12-10T22:41:09.118Z`, any offset)
/// into epoch milliseconds.
pub fn parse_rfc3339_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.len() < 20 || !s.is_ascii() {
        return None;
    }
    let b = s.as_bytes();
    if b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't' | b' ') {
        return None;
    }
    if b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (y, mo, d) = (num(&s[0..4])?, num(&s[5..7])?, num(&s[8..10])?);
    let (h, mi, sec) = (num(&s[11..13])?, num(&s[14..16])?, num(&s[17..19])?);
    if !valid_ymd_hms(mo, d, h, mi, sec) {
        return None;
    }
    let mut rest = &s[19..];
    let mut ms = 0i64;
    if let Some(frac) = rest.strip_prefix('.') {
        let digits = frac.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let mut f = frac[..digits].to_string();
        f.truncate(3);
        while f.len() < 3 {
            f.push('0');
        }
        ms = num(&f)?;
        rest = &frac[digits..];
    }
    let offset_min = match rest {
        "Z" | "z" => 0,
        o if o.len() == 6 && (o.starts_with('+') || o.starts_with('-')) && &o[3..4] == ":" => {
            let v = num(&o[1..3])? * 60 + num(&o[4..6])?;
            if o.starts_with('-') { -v } else { v }
        }
        _ => return None,
    };
    let days = days_from_civil(y, mo, d);
    let secs = days * 86_400 + h * 3600 + mi * 60 + sec - offset_min * 60;
    Some(secs * 1000 + ms)
}

/// Formats epoch milliseconds as `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn format_rfc3339_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let milli = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{milli:03}Z",
        tod / 3600,
        (tod % 3600) / 60,
        tod % 60
    )
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Parses an HTTP IMF-fixdate (`Thu, 10 Dec 2026 22:41:09 GMT`) into epoch
/// milliseconds. Obsolete RFC 850 / asctime forms are not accepted.
pub fn parse_http_date_ms(s: &str) -> Option<i64> {
    let parts: Vec<&str> = s.split_ascii_whitespace().collect();
    let [_, day, mon, year, time, "GMT"] = parts.as_slice() else {
        return None;
    };
    let d = num(day)?;
    let mo = MONTHS.iter().position(|m| m.eq_ignore_ascii_case(mon))? as i64 + 1;
    let y = num(year)?;
    let t: Vec<&str> = time.split(':').collect();
    let [h, mi, sec] = t.as_slice() else {
        return None;
    };
    let (h, mi, sec) = (num(h)?, num(mi)?, num(sec)?);
    if !valid_ymd_hms(mo, d, h, mi, sec) {
        return None;
    }
    Some((days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + sec) * 1000)
}

/// `t` as epoch milliseconds (0 before the epoch).
pub fn system_ms(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Epoch milliseconds as a `SystemTime` (clamped at the epoch).
pub fn ms_system(ms: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms.max(0) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_round_trips_and_offsets() {
        let ms = parse_rfc3339_ms("2026-12-10T22:41:09.118Z").unwrap();
        assert_eq!(format_rfc3339_ms(ms), "2026-12-10T22:41:09.118Z");
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339_ms("2026-12-10T23:41:09.118+01:00"),
            Some(ms),
            "offsets normalize to UTC"
        );
        assert_eq!(
            parse_rfc3339_ms("2026-12-10T22:41:09.1189999Z"),
            Some(ms),
            "extra fraction digits truncate"
        );
        assert_eq!(
            parse_rfc3339_ms("2024-02-29T00:00:00Z")
                .map(format_rfc3339_ms)
                .as_deref(),
            Some("2024-02-29T00:00:00.000Z")
        );
        for bad in [
            "",
            "2026-12-10",
            "2026-13-10T00:00:00Z",
            "2026-12-10T00:00:00",
            "x026-12-10T00:00:00Z",
        ] {
            assert_eq!(parse_rfc3339_ms(bad), None, "{bad}");
        }
    }

    #[test]
    fn http_date_parses_imf_fixdate() {
        let ms = parse_http_date_ms("Thu, 10 Dec 2026 22:41:09 GMT").unwrap();
        assert_eq!(format_rfc3339_ms(ms), "2026-12-10T22:41:09.000Z");
        assert_eq!(parse_http_date_ms("Thursday, 10-Dec-26 22:41:09 GMT"), None);
        assert_eq!(parse_http_date_ms("Thu, 10 Dec 2026 22:41:09 UTC"), None);
        assert_eq!(parse_http_date_ms("garbage"), None);
    }
}
