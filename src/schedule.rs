//! Five-field civil-time cron evaluation. Repeated wall times use the earliest instant.
use anyhow::{Result, anyhow, bail};
use chrono::{DateTime, Datelike, LocalResult, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use std::time::{Duration as StdDuration, Instant};

const EVALUATION_LIMIT: StdDuration = StdDuration::from_secs(1);

/// Share one cron allowance across a tick, pausing it during Board I/O.
pub(crate) struct TickBudget<'a> {
    remaining: StdDuration,
    cancelled: &'a dyn Fn() -> bool,
}

impl<'a> TickBudget<'a> {
    pub(crate) fn new(cancelled: &'a dyn Fn() -> bool) -> Self {
        Self {
            remaining: EVALUATION_LIMIT,
            cancelled,
        }
    }

    pub(crate) fn check_cancelled(&self) -> Result<()> {
        if (self.cancelled)() {
            bail!("schedule evaluation cancelled")
        }
        Ok(())
    }

    pub(crate) fn evaluate<T>(
        &mut self,
        f: impl FnOnce(&EvaluationBudget<'_>) -> Result<T>,
    ) -> Result<T> {
        let budget = EvaluationBudget {
            deadline: Instant::now() + self.remaining,
            cancelled: self.cancelled,
        };
        let result = budget
            .check()
            .and_then(|()| f(&budget))
            .and_then(|value| budget.check().map(|()| value));
        self.remaining = budget.deadline.saturating_duration_since(Instant::now());
        result
    }
}

pub struct EvaluationBudget<'a> {
    deadline: Instant,
    cancelled: &'a dyn Fn() -> bool,
}
impl<'a> EvaluationBudget<'a> {
    pub fn new(cancelled: &'a dyn Fn() -> bool) -> Self {
        Self {
            deadline: Instant::now() + EVALUATION_LIMIT,
            cancelled,
        }
    }
    pub fn check(&self) -> Result<()> {
        if Instant::now() >= self.deadline || (self.cancelled)() {
            bail!("schedule evaluation cancelled or budget exhausted")
        }
        Ok(())
    }
}
#[derive(Debug, Clone)]
struct Field {
    values: Vec<u32>,
    wildcard: bool,
}
impl Field {
    fn parse(raw: &str, min: u32, max: u32, names: &[&str]) -> Result<Self> {
        let number = |s: &str| -> Result<u32> {
            names
                .iter()
                .position(|n| n.eq_ignore_ascii_case(s))
                .map(|n| n as u32 + min)
                .map(Ok)
                .unwrap_or_else(|| s.parse().map_err(Into::into))
        };
        let mut values = Vec::new();
        for part in raw.split(',') {
            let (range, step) = match part.split_once('/') {
                Some((r, s)) => (r, s.parse::<u32>()?),
                None => (part, 1),
            };
            if step == 0 {
                bail!("zero cron step")
            }
            let (a, b) = if range == "*" {
                (min, max)
            } else if let Some((a, b)) = range.split_once('-') {
                (number(a)?, number(b)?)
            } else {
                let a = number(range)?;
                (a, if part.contains('/') { max } else { a })
            };
            if a < min || b > max || a > b {
                bail!("cron field out of range: {raw}")
            }
            values.extend((a..=b).step_by(step as usize));
        }
        values.sort_unstable();
        values.dedup();
        Ok(Self {
            values,
            wildcard: raw.split(',').any(|p| p.starts_with('*')),
        })
    }
    fn has(&self, n: u32) -> bool {
        self.values.contains(&n)
    }
}
#[derive(Debug, Clone)]
pub struct CronSchedule {
    minute: Field,
    hour: Field,
    dom: Field,
    month: Field,
    dow: Field,
}
#[derive(Debug)]
pub struct MissedOccurrences {
    pub total: u64,
    pub tail: Vec<DateTime<Utc>>,
    pub next: DateTime<Utc>,
}
impl CronSchedule {
    pub fn parse(raw: &str) -> Result<Self> {
        let raw = match raw {
            "@hourly" => "0 * * * *",
            "@daily" => "0 0 * * *",
            "@weekly" => "0 0 * * 0",
            "@monthly" => "0 0 1 * *",
            s => s,
        };
        let f: Vec<_> = raw.split_whitespace().collect();
        if f.len() != 5 {
            bail!("cron requires five fields")
        }
        let mut s = Self {
            minute: Field::parse(f[0], 0, 59, &[])?,
            hour: Field::parse(f[1], 0, 23, &[])?,
            dom: Field::parse(f[2], 1, 31, &[])?,
            month: Field::parse(
                f[3],
                1,
                12,
                &[
                    "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV",
                    "DEC",
                ],
            )?,
            dow: Field::parse(
                f[4],
                0,
                7,
                &["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"],
            )?,
        };
        for v in &mut s.dow.values {
            if *v == 7 {
                *v = 0;
            }
        }
        let mut d = NaiveDate::from_ymd_opt(2000, 1, 1).unwrap();
        while d.year() < 2400 {
            if s.matches(d) {
                return Ok(s);
            }
            d = d.succ_opt().unwrap();
        }
        bail!("cron has no possible calendar date")
    }
    fn matches(&self, d: NaiveDate) -> bool {
        let dom = self.dom.has(d.day());
        let dow = self.dow.has(d.weekday().num_days_from_sunday());
        self.month.has(d.month())
            && if self.dom.wildcard || self.dow.wildcard {
                dom && dow
            } else {
                dom || dow
            }
    }
    fn slots(&self, d: NaiveDate, tz: Tz, b: &EvaluationBudget<'_>) -> Result<Vec<DateTime<Utc>>> {
        let mut slots = Vec::new();
        for h in &self.hour.values {
            for m in &self.minute.values {
                b.check()?;
                let local = d.and_hms_opt(*h, *m, 0).unwrap();
                match tz.from_local_datetime(&local) {
                    LocalResult::Single(t) => {
                        slots.push(t.with_timezone(&Utc));
                    }
                    LocalResult::Ambiguous(a, c) => {
                        slots.push(a.min(c).with_timezone(&Utc));
                    }
                    LocalResult::None => {
                        b.check()?;
                        let end = chrono_tz::GapInfo::new(&local, &tz)
                            .and_then(|g| g.end)
                            .ok_or_else(|| anyhow!("calendar gap outside timezone range"))?;
                        slots.push(end.with_timezone(&Utc));
                    }
                }
            }
        }
        slots.sort_unstable();
        slots.dedup();
        Ok(slots)
    }
    pub fn next_after(&self, now: DateTime<Utc>, tz: Tz) -> Result<DateTime<Utc>> {
        self.next_with_budget(now, tz, &EvaluationBudget::new(&|| false))
    }
    pub fn next_with_budget(
        &self,
        now: DateTime<Utc>,
        tz: Tz,
        b: &EvaluationBudget<'_>,
    ) -> Result<DateTime<Utc>> {
        let mut d = now.with_timezone(&tz).date_naive();
        loop {
            b.check()?;
            if self.matches(d) {
                for t in self.slots(d, tz, b)? {
                    if t > now {
                        return Ok(t);
                    }
                }
            }
            d = d.succ_opt().ok_or_else(|| anyhow!("calendar overflow"))?;
        }
    }
    pub fn missed_between(
        &self,
        first: DateTime<Utc>,
        now: DateTime<Utc>,
        tz: Tz,
    ) -> Result<MissedOccurrences> {
        self.missed_with_budget(first, now, tz, &EvaluationBudget::new(&|| false))
    }
    pub fn missed_with_budget(
        &self,
        first: DateTime<Utc>,
        now: DateTime<Utc>,
        tz: Tz,
        b: &EvaluationBudget<'_>,
    ) -> Result<MissedOccurrences> {
        // Only optimize with identical source databases. A dependency update that changes
        // either version safely falls back to slot enumeration until the pair is updated.
        let transitions = if jiff_tzdb::VERSION == Some(chrono_tz::IANA_TZDB_VERSION) {
            jiff_tzdb::get(tz.name())
                .and_then(|(name, data)| jiff::tz::TimeZone::tzif(name, data).ok())
        } else {
            None
        };
        let first_date = first.with_timezone(&tz).date_naive();
        // A gap maps its originating slots to the transition instant. Every
        // chrono timezone offset is strictly within +/-24 hours, so any slot
        // mapping at or after first has a civil timestamp after first UTC -24h.
        // This includes skipped dates without depending on the TZif fast path.
        let start = first
            .naive_utc()
            .checked_sub_signed(chrono::Duration::days(1))
            .ok_or_else(|| anyhow!("calendar overflow"))?
            .date();
        let mut d = now.with_timezone(&tz).date_naive();
        let mut total = 0;
        let mut tail = Vec::new();
        let mut previous = None;
        while d >= start {
            b.check()?;
            if self.matches(d) {
                let constant_start = if d > first_date && d < now.with_timezone(&tz).date_naive() {
                    constant_day_start(d, tz, transitions.as_ref())
                } else {
                    None
                };
                if let Some(day_start) = constant_start {
                    total += (self.hour.values.len() * self.minute.values.len()) as u64;
                    // The preceding civil date may contain gap slots shifted to
                    // this day's first slot. Keep the same boundary deduplication
                    // as the enumerated path, even once the tail is full.
                    previous = Some(
                        day_start
                            + chrono::Duration::minutes(
                                (self.hour.values[0] * 60 + self.minute.values[0]) as i64,
                            ),
                    );
                    if tail.len() < 100 {
                        for h in self.hour.values.iter().rev() {
                            for m in self.minute.values.iter().rev() {
                                if tail.len() < 100 {
                                    tail.push(
                                        day_start
                                            + chrono::Duration::minutes((*h * 60 + *m) as i64),
                                    );
                                }
                            }
                        }
                    }
                } else {
                    for t in self.slots(d, tz, b)?.into_iter().rev() {
                        if t >= first && t <= now && previous != Some(t) {
                            total += 1;
                            if tail.len() < 100 {
                                tail.push(t);
                            }
                            previous = Some(t);
                        }
                    }
                }
            }
            d = d.pred_opt().ok_or_else(|| anyhow!("calendar overflow"))?;
        }
        tail.reverse();
        Ok(MissedOccurrences {
            total,
            tail,
            next: self.next_with_budget(now, tz, b)?,
        })
    }
}

/// Proves the civil day is a single 24-hour offset span using actual transition
/// timestamps, rather than assuming equal endpoint offsets imply no transition.
fn constant_day_start(
    d: NaiveDate,
    tz: Tz,
    transitions: Option<&jiff::tz::TimeZone>,
) -> Option<DateTime<Utc>> {
    let start = tz
        .from_local_datetime(&d.and_hms_opt(0, 0, 0)?)
        .single()?
        .with_timezone(&Utc);
    if tz == Tz::UTC {
        return Some(start);
    }
    let end = tz
        .from_local_datetime(&d.succ_opt()?.and_hms_opt(0, 0, 0)?)
        .single()?
        .with_timezone(&Utc);
    if end - start != chrono::Duration::days(1) {
        return None;
    }
    let timestamp = jiff::Timestamp::from_second(start.timestamp().checked_sub(1)?).ok()?;
    let next = transitions?.following(timestamp).next();
    if next.is_some_and(|t| t.timestamp().as_second() < end.timestamp()) {
        return None;
    }
    Some(start)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn t(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }
    #[test]
    fn wildcard_constraints_and_restricted_or() {
        for (rule, expected) in [
            ("0 9 */2 * MON", vec![5, 19]),
            ("0 9 */2 * */2", vec![1, 3, 11, 13, 15, 17, 25, 27, 29, 31]),
            ("0 9 1 * MON", vec![1, 5, 12, 19, 26]),
        ] {
            let c = CronSchedule::parse(rule).unwrap();
            let mut cursor = t("2025-12-31T23:59:59Z");
            let mut days = vec![];
            loop {
                cursor = c.next_after(cursor, Tz::UTC).unwrap();
                if cursor.month() != 1 {
                    assert_eq!(cursor.month(), 2);
                    break;
                }
                days.push(cursor.day());
            }
            assert_eq!(days, expected);
        }
        let c = CronSchedule::parse("0 9 1 * */2").unwrap();
        let mut cursor = t("2025-12-31T23:59:59Z");
        let mut months = vec![];
        loop {
            cursor = c.next_after(cursor, Tz::UTC).unwrap();
            if cursor.year() != 2026 {
                assert_eq!(cursor.year(), 2027);
                break;
            }
            assert_eq!(cursor.day(), 1);
            months.push(cursor.month());
        }
        assert_eq!(months, vec![1, 2, 3, 8, 9, 10, 11, 12]);
    }
    #[test]
    fn dst_gaps_and_folds() {
        let toronto: Tz = "America/Toronto".parse().unwrap();
        let c = CronSchedule::parse("30 2 * * *").unwrap();
        assert_eq!(
            c.next_after(t("2026-03-08T00:00:00Z"), toronto).unwrap(),
            t("2026-03-08T07:00:00Z")
        );
        let c = CronSchedule::parse("30 1 * * *").unwrap();
        assert_eq!(
            c.next_after(t("2026-11-01T00:00:00Z"), toronto).unwrap(),
            t("2026-11-01T05:30:00Z")
        );
        assert_eq!(
            c.next_after(t("2026-11-01T05:31:00Z"), toronto).unwrap(),
            t("2026-11-02T06:30:00Z")
        );
        let lord: Tz = "Australia/Lord_Howe".parse().unwrap();
        assert_eq!(
            CronSchedule::parse("15 2 * * *")
                .unwrap()
                .next_after(t("2026-10-03T14:00:00Z"), lord)
                .unwrap(),
            t("2026-10-03T15:30:00Z")
        );
    }
    #[test]
    fn skipped_date_collision_with_optimized_destination_day() {
        let c = CronSchedule::parse("0 0 * * *").unwrap();
        let m = c
            .missed_between(
                t("2011-12-29T10:00:00Z"),
                t("2012-01-01T10:00:00Z"),
                "Pacific/Apia".parse().unwrap(),
            )
            .unwrap();
        assert_eq!(m.total, 4);
        assert_eq!(
            m.tail,
            vec![
                t("2011-12-29T10:00:00Z"),
                t("2011-12-30T10:00:00Z"),
                t("2011-12-31T10:00:00Z"),
                t("2012-01-01T10:00:00Z"),
            ]
        );
    }
    #[test]
    fn syntax_and_feasibility() {
        for s in [
            "",
            "* * * * * *",
            "0 0 30 FEB *",
            "0/0 * * * *",
            "60 * * * *",
            "0 0 * * MON-BOGUS",
            "0 0 * * 8",
            "0 0 * * 5-2",
        ] {
            assert!(CronSchedule::parse(s).is_err(), "{s}");
        }
        for s in [
            "@hourly",
            "@daily",
            "@weekly",
            "@monthly",
            "0,30 9-17/2 * JAN,dec MON-FRI",
            "0 0 29 FEB *",
        ] {
            assert!(CronSchedule::parse(s).is_ok(), "{s}");
        }
    }
    #[test]
    fn skipped_date_replay_and_destination_collisions() {
        let zone = "Pacific/Apia".parse().unwrap();
        let first = t("2011-12-30T10:00:00Z");
        for (rule, end, expected, next) in [
            (
                "0 0 30 DEC *",
                first,
                vec![first],
                t("2012-12-29T10:00:00Z"),
            ),
            (
                "0 0 30 DEC *",
                t("2012-01-02T00:00:00Z"),
                vec![first],
                t("2012-12-29T10:00:00Z"),
            ),
            (
                "0 0 30,31 DEC *",
                first,
                vec![first],
                t("2012-12-29T10:00:00Z"),
            ),
            (
                "0 0 * * *",
                t("2012-01-01T10:00:00Z"),
                vec![first, t("2011-12-31T10:00:00Z"), t("2012-01-01T10:00:00Z")],
                t("2012-01-02T10:00:00Z"),
            ),
        ] {
            let c = CronSchedule::parse(rule).unwrap();
            assert_eq!(
                c.next_after(t("2011-12-29T10:00:00Z"), zone).unwrap(),
                first
            );
            let m = c.missed_between(first, end, zone).unwrap();
            assert_eq!(m.total, expected.len() as u64, "{rule}");
            assert_eq!(m.tail, expected, "{rule}");
            assert_eq!(m.next, next, "{rule}");
        }
    }
    #[test]
    fn ten_year_exact_tail() {
        let start = Instant::now();
        let m = CronSchedule::parse("* * * * *")
            .unwrap()
            .missed_between(
                t("2020-01-01T00:00:00Z"),
                t("2030-01-01T00:00:00Z"),
                Tz::UTC,
            )
            .unwrap();
        assert_eq!(m.total, 5_260_321);
        assert_eq!(m.tail.len(), 100);
        assert_eq!(m.tail[0], t("2029-12-31T22:21:00Z"));
        assert_eq!(m.next, t("2030-01-01T00:01:00Z"));
        eprintln!("ten-year calendar {:?}", start.elapsed());
    }
    #[test]
    fn expired_deadline_stops_next_and_missed_searches() {
        let cron = CronSchedule::parse("* * * * *").unwrap();
        let now = t("2026-01-01T00:00:00Z");
        let expired = EvaluationBudget {
            deadline: Instant::now(),
            cancelled: &|| false,
        };
        assert!(cron.next_with_budget(now, Tz::UTC, &expired).is_err());
        assert!(
            cron.missed_with_budget(now, now, Tz::UTC, &expired)
                .is_err()
        );
    }

    #[test]
    fn tick_budget_pauses_between_evaluations() {
        let mut tick = TickBudget::new(&|| false);
        tick.evaluate(|_| Ok(())).unwrap();
        std::thread::sleep(EVALUATION_LIMIT);
        tick.evaluate(|_| Ok(())).unwrap();
    }

    #[test]
    fn tick_budget_charges_work_even_without_inner_checks() {
        let mut tick = TickBudget::new(&|| false);
        let result = tick.evaluate(|_| {
            std::thread::sleep(EVALUATION_LIMIT);
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(tick.remaining, StdDuration::ZERO);
        assert!(
            tick.evaluate::<()>(|_| panic!("exhausted budget reset"))
                .is_err()
        );
    }

    #[test]
    fn evaluation_error_precedes_post_check() {
        let cancelled = std::cell::Cell::new(false);
        let check = || cancelled.get();
        let mut tick = TickBudget::new(&check);
        let error = tick
            .evaluate::<()>(|_| {
                cancelled.set(true);
                bail!("calendar overflow")
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "calendar overflow");
    }

    #[test]
    fn deterministic_cancel() {
        let c = CronSchedule::parse("* * * * *").unwrap();
        assert!(
            c.next_with_budget(
                t("2026-01-01T00:00:00Z"),
                Tz::UTC,
                &EvaluationBudget::new(&|| true)
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod reference_tests {
    use super::*;
    #[test]
    fn optimized_replay_agrees_with_successive_occurrences() {
        for (rule, zone, start, end) in [
            (
                "*/7 1-4 * * *",
                "America/Toronto",
                "2026-03-07T00:00:00Z",
                "2026-03-10T00:00:00Z",
            ),
            (
                "*/7 1-4 * * *",
                "America/Toronto",
                "2026-10-31T00:00:00Z",
                "2026-11-03T00:00:00Z",
            ),
            (
                "*/7 1-4 * * *",
                "UTC",
                "2026-03-07T00:00:00Z",
                "2026-03-10T00:00:00Z",
            ),
            (
                "*/7 1-4 * * *",
                "Australia/Lord_Howe",
                "2026-10-03T00:00:00Z",
                "2026-10-06T00:00:00Z",
            ),
        ] {
            let c = CronSchedule::parse(rule).unwrap();
            let z = zone.parse().unwrap();
            let start: DateTime<Utc> = start.parse().unwrap();
            let end = end.parse().unwrap();
            let first = c.next_after(start, z).unwrap();
            let m = c.missed_between(first, end, z).unwrap();
            let mut all = vec![];
            let mut cursor = first;
            while cursor <= end {
                all.push(cursor);
                cursor = c.next_after(cursor, z).unwrap();
            }
            assert_eq!(m.total, all.len() as u64);
            assert_eq!(m.tail, all[all.len().saturating_sub(100)..]);
            assert_eq!(m.next, cursor);
        }
    }
}
