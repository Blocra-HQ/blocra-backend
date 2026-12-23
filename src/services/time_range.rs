//! Time frames for analysis, shared by every endpoint that takes one.
//!
//! A time frame is either a `range` or an explicit `from`/`to`:
//!
//! - `range`: `all`, `today`, `yesterday`, or a number and a unit: `24h`,
//!   `7d`, `2w`, `1m` (calendar months), `1y`. Rolling: it ends now.
//! - `from` / `to`: a date (`2026-11-01`, UTC; a `to` date includes that
//!   whole day), an RFC 3339 time, or unix seconds. `to` defaults to now.
//!
//! Endpoints that work on whole UTC days (traction reports, daily tables)
//! use [`TimeFrame::days`] to turn the frame into a day span.

use chrono::{DateTime, Months, NaiveDate, TimeZone, Utc};
use serde::Serialize;

use crate::errors::AppError;

/// The default when an endpoint gets no time frame.
pub const DEFAULT_RANGE: &str = "7d";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TimeFrame {
    /// Start, unix seconds (inclusive).
    pub from: i64,
    /// End, unix seconds (exclusive).
    pub to: i64,
    /// What was asked for, e.g. "7d", "all", or "custom".
    pub label: String,
    /// True for `all`: from the start of collected data.
    pub all_time: bool,
}

/// A span of whole UTC days, both ends included.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DaySpan {
    pub from: String,
    pub to: String,
    pub days: i64,
}

fn bad(msg: impl Into<String>) -> AppError {
    AppError::BadRequest(msg.into())
}

fn midnight(d: NaiveDate) -> i64 {
    d.and_hms_opt(0, 0, 0).map(|t| t.and_utc().timestamp()).unwrap_or(0)
}

fn date_of(ts: i64) -> NaiveDate {
    DateTime::from_timestamp(ts, 0).map(|t| t.date_naive()).unwrap_or_default()
}

/// A point in time: a date, an RFC 3339 time or unix seconds. A date is
/// its midnight, or the next midnight when `end_of_day` (so `to=2026-11-01`
/// includes the 1st).
fn instant(s: &str, end_of_day: bool) -> Result<i64, AppError> {
    let s = s.trim();
    if let Ok(n) = s.parse::<i64>() {
        return Ok(n);
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Ok(midnight(if end_of_day { d.succ_opt().unwrap_or(d) } else { d }));
    }
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.timestamp())
        .map_err(|_| bad(format!("Can't read the time \"{s}\": use a date (2026-11-01), an ISO time or unix seconds")))
}

/// Parses a time frame. `now` is the current time and `data_start` the time
/// of the oldest collected data (the start of `all`).
pub fn parse(
    range: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
    now: i64,
    data_start: Option<i64>,
) -> Result<TimeFrame, AppError> {
    let range = range.map(str::trim).filter(|r| !r.is_empty());
    let from = from.map(str::trim).filter(|r| !r.is_empty());
    let to_given = to.map(str::trim).filter(|r| !r.is_empty());
    if range.is_some() && (from.is_some() || to_given.is_some()) {
        return Err(bad("Give either range or from/to, not both"));
    }
    let frame = if let Some(f) = from {
        let start = instant(f, false)?;
        let end = match to_given {
            Some(t) => instant(t, true)?,
            None => now,
        }
        .min(now);
        TimeFrame { from: start, to: end, label: "custom".into(), all_time: false }
    } else if to_given.is_some() {
        return Err(bad("A custom time frame needs from (to is optional)"));
    } else {
        let range = range.unwrap_or(DEFAULT_RANGE).to_ascii_lowercase();
        let today = midnight(date_of(now));
        let start = match range.as_str() {
            "all" | "all_time" | "alltime" => data_start.unwrap_or(now).min(now),
            "today" => today,
            "yesterday" => {
                return Ok(TimeFrame { from: today - 86_400, to: today, label: range, all_time: false });
            }
            other => {
                let split = other.find(|c: char| !c.is_ascii_digit()).ok_or_else(|| unknown(other))?;
                let (n, unit) = other.split_at(split);
                let n: i64 = n.parse().map_err(|_| unknown(other))?;
                if n <= 0 {
                    return Err(bad(format!("The range \"{other}\" must be longer than zero")));
                }
                match unit {
                    "h" | "hour" | "hours" => now - n * 3600,
                    "d" | "day" | "days" => now - n * 86_400,
                    "w" | "week" | "weeks" => now - n * 7 * 86_400,
                    "m" | "mo" | "month" | "months" => months_before(now, n)?,
                    "y" | "year" | "years" => months_before(now, n.saturating_mul(12))?,
                    _ => return Err(unknown(other)),
                }
            }
        };
        TimeFrame { from: start, to: now, all_time: range.starts_with("all"), label: range }
    };
    if frame.from >= frame.to {
        return Err(bad("The time frame is empty: from must be before to (and before now)"));
    }
    Ok(frame)
}

fn unknown(r: &str) -> AppError {
    bad(format!(
        "Unknown range \"{r}\": use all, today, yesterday, or a number and unit such as 24h, 7d, 2w, 1m, 1y"
    ))
}

fn months_before(now: i64, n: i64) -> Result<i64, AppError> {
    let t = Utc.timestamp_opt(now, 0).single().ok_or_else(|| bad("Bad current time"))?;
    let months = u32::try_from(n).map_err(|_| bad("Range too long"))?;
    Ok(t.checked_sub_months(Months::new(months)).map(|t| t.timestamp()).unwrap_or(0))
}

impl TimeFrame {
    /// Length in seconds.
    pub fn seconds(&self) -> i64 {
        self.to - self.from
    }

    /// The whole UTC days the frame touches, e.g. a 24-hour window ending at
    /// 10:00 touches yesterday and today.
    pub fn days(&self) -> DaySpan {
        let first = date_of(self.from);
        let last = date_of(self.to - 1);
        DaySpan {
            from: first.to_string(),
            to: last.to_string(),
            days: (last - first).num_days() + 1,
        }
    }

    /// Whole UTC days for day-based results (reports): `today` and anything
    /// under a day is one day, `Nd` is N days ending today, longer ranges are
    /// the days they touch; `all` starts on the first collected day.
    pub fn report_days(&self) -> DaySpan {
        if self.label.ends_with('d') && self.label[..self.label.len() - 1].chars().all(|c| c.is_ascii_digit()) {
            // "7d" means the last 7 calendar days including today, as before.
            let n: i64 = self.label[..self.label.len() - 1].parse().unwrap_or(1);
            let last = date_of(self.to - 1);
            let first = last - chrono::Duration::days(n - 1);
            return DaySpan { from: first.to_string(), to: last.to_string(), days: n };
        }
        self.days()
    }
}

/// A calendar period for Proof Reports: a quarter (`2026-Q3`), a month
/// (`2026-07`), a year (`2026`) or custom dates (`2026-07-01..2026-08-15`).
/// All boundaries are UTC days; `to` is inclusive.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CalendarPeriod {
    /// `quarter`, `month`, `year` or `custom`.
    pub kind: String,
    /// The canonical label, e.g. `2026-Q3`.
    pub label: String,
    /// First day, `YYYY-MM-DD`.
    pub from: String,
    /// Last day (inclusive), `YYYY-MM-DD`.
    pub to: String,
}

fn ymd(y: i32, m: u32, d: u32) -> Result<NaiveDate, AppError> {
    NaiveDate::from_ymd_opt(y, m, d).ok_or_else(|| bad("Invalid date in period"))
}

fn month_end(y: i32, m: u32) -> Result<NaiveDate, AppError> {
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    Ok(ymd(ny, nm, 1)? - chrono::Duration::days(1))
}

fn period_error(s: &str) -> AppError {
    bad(format!(
        "Unknown period \"{s}\": use a quarter (2026-Q3), a month (2026-07), a year (2026) or dates (2026-07-01..2026-08-15)"
    ))
}

impl CalendarPeriod {
    /// Parses a period. Years must be 2000-2100 so typos fail loudly.
    pub fn parse(s: &str) -> Result<Self, AppError> {
        let s = s.trim();
        let year = |y: &str| -> Result<i32, AppError> {
            let y: i32 = y.parse().map_err(|_| period_error(s))?;
            if (2000..=2100).contains(&y) {
                Ok(y)
            } else {
                Err(period_error(s))
            }
        };
        if let Some((a, b)) = s.split_once("..") {
            let from = NaiveDate::parse_from_str(a.trim(), "%Y-%m-%d").map_err(|_| period_error(s))?;
            let to = NaiveDate::parse_from_str(b.trim(), "%Y-%m-%d").map_err(|_| period_error(s))?;
            if to < from {
                return Err(bad("The period ends before it starts"));
            }
            if (to - from).num_days() > 366 {
                return Err(bad("A custom period covers at most 366 days"));
            }
            return Ok(Self { kind: "custom".into(), label: format!("{from}..{to}"), from: from.to_string(), to: to.to_string() });
        }
        let upper = s.to_ascii_uppercase();
        if let Some((y, q)) = upper.split_once("-Q") {
            let y = year(y)?;
            let q: u32 = q.parse().map_err(|_| period_error(s))?;
            if !(1..=4).contains(&q) {
                return Err(period_error(s));
            }
            let first = (q - 1) * 3 + 1;
            return Ok(Self {
                kind: "quarter".into(),
                label: format!("{y}-Q{q}"),
                from: ymd(y, first, 1)?.to_string(),
                to: month_end(y, first + 2)?.to_string(),
            });
        }
        if let Some((y, m)) = s.split_once('-') {
            let y = year(y)?;
            let m: u32 = m.parse().map_err(|_| period_error(s))?;
            if !(1..=12).contains(&m) || s.len() != 7 {
                return Err(period_error(s));
            }
            return Ok(Self {
                kind: "month".into(),
                label: format!("{y}-{m:02}"),
                from: ymd(y, m, 1)?.to_string(),
                to: month_end(y, m)?.to_string(),
            });
        }
        let y = year(s)?;
        Ok(Self { kind: "year".into(), label: y.to_string(), from: ymd(y, 1, 1)?.to_string(), to: ymd(y, 12, 31)?.to_string() })
    }

    fn dates(&self) -> (NaiveDate, NaiveDate) {
        let p = |d: &str| NaiveDate::parse_from_str(d, "%Y-%m-%d").unwrap_or_default();
        (p(&self.from), p(&self.to))
    }

    /// Number of days, both ends included.
    pub fn days(&self) -> i64 {
        let (a, b) = self.dates();
        (b - a).num_days() + 1
    }

    /// Start (inclusive) and end (exclusive) as unix seconds.
    pub fn bounds(&self) -> (i64, i64) {
        let (a, b) = self.dates();
        (midnight(a), midnight(b.succ_opt().unwrap_or(b)))
    }

    /// The period before: the previous quarter, month or year, or for
    /// custom dates the same number of days just before.
    pub fn previous(&self) -> Self {
        let (a, _) = self.dates();
        let before = a.pred_opt().unwrap_or(a);
        use chrono::Datelike;
        let spec = match self.kind.as_str() {
            "quarter" => format!("{}-Q{}", before.year(), (before.month() - 1) / 3 + 1),
            "month" => format!("{}-{:02}", before.year(), before.month()),
            "year" => before.year().to_string(),
            _ => {
                let start = a - chrono::Duration::days(self.days());
                format!("{start}..{before}")
            }
        };
        Self::parse(&spec).unwrap_or_else(|_| self.clone())
    }

    /// This period and the `n - 1` before it, oldest first.
    pub fn with_previous(&self, n: usize) -> Vec<Self> {
        let mut out = vec![self.clone()];
        while out.len() < n {
            let prev = out[out.len() - 1].previous();
            if prev == out[out.len() - 1] {
                break;
            }
            out.push(prev);
        }
        out.reverse();
        out
    }
}

/// `YYYY-MM-DD` of a unix time, UTC.
#[cfg(test)]
pub fn day(ts: i64) -> String {
    date_of(ts).to_string()
}

/// Start of the UTC day `YYYY-MM-DD`.
#[cfg(test)]
pub fn day_start(day: &str) -> Option<i64> {
    NaiveDate::parse_from_str(day, "%Y-%m-%d").ok().map(midnight)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2026-11-16 15:00:00 UTC
    const NOW: i64 = 1_794_841_200;

    fn p(range: Option<&str>, from: Option<&str>, to: Option<&str>) -> Result<TimeFrame, AppError> {
        parse(range, from, to, NOW, Some(NOW - 40 * 86_400))
    }

    #[test]
    fn rolling_ranges_end_now() {
        assert_eq!(day(NOW), "2026-11-16");
        let f = p(Some("24h"), None, None).unwrap();
        assert_eq!((f.from, f.to, f.seconds()), (NOW - 86_400, NOW, 86_400));
        assert_eq!(p(Some("7d"), None, None).unwrap().seconds(), 7 * 86_400);
        assert_eq!(p(Some("2w"), None, None).unwrap().seconds(), 14 * 86_400);
        assert_eq!(p(None, None, None).unwrap().label, "7d", "default");
        // Calendar month: 2026-10-16 15:00.
        let m = p(Some("1m"), None, None).unwrap();
        assert_eq!(day(m.from), "2026-10-16");
        assert_eq!(day(p(Some("1y"), None, None).unwrap().from), "2025-11-16");
        assert_eq!(p(Some("90D"), None, None).unwrap().seconds(), 90 * 86_400, "case-insensitive");
    }

    #[test]
    fn named_ranges() {
        let all = p(Some("all"), None, None).unwrap();
        assert!(all.all_time);
        assert_eq!(all.from, NOW - 40 * 86_400);
        // No data yet: all-time is empty.
        assert!(parse(Some("all"), None, None, NOW, None).is_err());
        let today = p(Some("today"), None, None).unwrap();
        assert_eq!((day(today.from), today.seconds()), ("2026-11-16".into(), 15 * 3600));
        let y = p(Some("yesterday"), None, None).unwrap();
        assert_eq!((day(y.from), y.seconds()), ("2026-11-15".into(), 86_400));
    }

    #[test]
    fn custom_frames() {
        let f = p(None, Some("2026-11-01"), Some("2026-11-03")).unwrap();
        assert_eq!(f.days(), DaySpan { from: "2026-11-01".into(), to: "2026-11-03".into(), days: 3 });
        assert_eq!(f.label, "custom");
        // `to` defaults to now and is capped at now.
        let open = p(None, Some("2026-11-10T12:00:00Z"), None).unwrap();
        assert_eq!(open.to, NOW);
        assert_eq!(p(None, Some("2026-11-10"), Some("2030-01-01")).unwrap().to, NOW);
        let unix = p(None, Some(&(NOW - 3600).to_string()), None).unwrap();
        assert_eq!(unix.seconds(), 3600);
    }

    #[test]
    fn rejects_bad_frames() {
        for (r, f, t) in [
            (Some("7x"), None, None),
            (Some("0d"), None, None),
            (Some("week"), None, None),
            (Some("-3d"), None, None),
            (Some("7d"), Some("2026-11-01"), None),
            (None, None, Some("2026-11-01")),
            (None, Some("2026-11-05"), Some("2026-11-01")),
            (None, Some("2027-01-01"), None),
            (None, Some("last tuesday"), None),
        ] {
            assert!(p(r, f, t).is_err(), "{r:?} {f:?} {t:?} should be rejected");
        }
    }

    #[test]
    fn day_spans() {
        // A 24-hour window ending at 15:00 touches two days.
        assert_eq!(p(Some("24h"), None, None).unwrap().days().days, 2);
        // Reports keep "7d" as the last 7 calendar days including today.
        let r = p(Some("7d"), None, None).unwrap().report_days();
        assert_eq!((r.from.as_str(), r.to.as_str(), r.days), ("2026-11-10", "2026-11-16", 7));
        assert_eq!(p(Some("today"), None, None).unwrap().report_days().days, 1);
        assert_eq!(p(Some("all"), None, None).unwrap().report_days().days, 41);
        assert_eq!(day_start("2026-11-16"), Some(NOW - 15 * 3600));
    }

    #[test]
    fn quarters_are_utc_calendar_quarters() {
        let q = CalendarPeriod::parse("2026-q1").unwrap();
        assert_eq!((q.label.as_str(), q.from.as_str(), q.to.as_str(), q.days()), ("2026-Q1", "2026-01-01", "2026-03-31", 90));
        let q2 = CalendarPeriod::parse("2024-Q1").unwrap();
        assert_eq!(q2.days(), 91, "leap year Q1");
        for (spec, from, to) in [("2026-Q2", "2026-04-01", "2026-06-30"), ("2026-Q3", "2026-07-01", "2026-09-30"), ("2026-Q4", "2026-10-01", "2026-12-31")] {
            let p = CalendarPeriod::parse(spec).unwrap();
            assert_eq!((p.from.as_str(), p.to.as_str()), (from, to));
        }
        // Bounds are UTC midnights; the end is exclusive.
        let (a, b) = CalendarPeriod::parse("2026-Q4").unwrap().bounds();
        assert_eq!(day(a), "2026-10-01");
        assert_eq!(a % 86_400, 0);
        assert_eq!(day(b - 1), "2026-12-31");
        assert_eq!(day(b), "2027-01-01");
        assert!(CalendarPeriod::parse("2026-Q5").is_err());
        assert!(CalendarPeriod::parse("2026-Q0").is_err());
    }

    #[test]
    fn months_years_custom_and_previous() {
        let m = CalendarPeriod::parse("2026-02").unwrap();
        assert_eq!((m.to.as_str(), m.days()), ("2026-02-28", 28));
        assert_eq!(CalendarPeriod::parse("2024-02").unwrap().to, "2024-02-29");
        assert_eq!(CalendarPeriod::parse("2026-01").unwrap().previous().label, "2025-12");
        assert_eq!(CalendarPeriod::parse("2026-Q1").unwrap().previous().label, "2025-Q4");
        assert_eq!(CalendarPeriod::parse("2026").unwrap().previous().label, "2025");
        let c = CalendarPeriod::parse("2026-07-01..2026-07-10").unwrap();
        assert_eq!((c.kind.as_str(), c.days()), ("custom", 10));
        let pc = c.previous();
        assert_eq!((pc.from.as_str(), pc.to.as_str()), ("2026-06-21", "2026-06-30"));
        let three: Vec<String> = CalendarPeriod::parse("2026-Q3").unwrap().with_previous(3).into_iter().map(|p| p.label).collect();
        assert_eq!(three, ["2026-Q1", "2026-Q2", "2026-Q3"]);
        for bad in ["2026-13", "26", "1999", "2026-07-10..2026-07-01", "2026-7", "Q3", "2025-01-01..2026-06-01"] {
            assert!(CalendarPeriod::parse(bad).is_err(), "{bad}");
        }
    }
}
