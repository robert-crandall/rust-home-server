use chrono::{DateTime, LocalResult, NaiveDate, TimeZone as _, Utc};
pub use chrono_tz::Tz;

pub const DEFAULT_TIMEZONE: Tz = chrono_tz::UTC;
pub const DEFAULT_TIMEZONE_NAME: &str = "UTC";
pub const MAX_TIMEZONE_LEN: usize = 64;

/// Half-open UTC interval `[start_utc, end_utc)` covering a civil date in a timezone.
///
/// On DST transition days, `end_utc - start_utc` is not 24 hours (e.g. 23h or 25h,
/// or 23.5h / 24.5h in `Australia/Lord_Howe`). For a completely skipped calendar date
/// (such as `Pacific/Apia` on `2011-12-30`), `start_utc == end_utc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CivilDayBounds {
    pub date: NaiveDate,
    pub start_utc: DateTime<Utc>,
    pub end_utc: DateTime<Utc>,
}

/// Validates and parses an IANA timezone name using embedded `chrono-tz` rules.
///
/// Rejects empty values, `"Local"` (case-insensitive), control characters,
/// overlong inputs, and unknown or miscased timezone names.
pub fn parse_timezone(raw: &str) -> Result<Tz, String> {
    if raw.chars().any(char::is_control) {
        return Err("timezone contains invalid characters".to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("timezone must not be empty".to_string());
    }
    if trimmed.len() > MAX_TIMEZONE_LEN {
        return Err(format!(
            "timezone must be at most {MAX_TIMEZONE_LEN} characters"
        ));
    }
    if trimmed.eq_ignore_ascii_case("local") {
        return Err("timezone 'Local' is not allowed; use an IANA timezone name".to_string());
    }
    trimmed
        .parse::<Tz>()
        .map_err(|_| format!("unknown IANA timezone '{trimmed}'"))
}

/// Validates an IANA timezone name and returns its canonical `chrono-tz` name.
pub fn validate_timezone(raw: &str) -> Result<&'static str, String> {
    parse_timezone(raw).map(|tz| tz.name())
}

/// Returns the civil calendar date for `now` in `tz`.
pub fn date_in_tz(now: DateTime<Utc>, tz: Tz) -> NaiveDate {
    now.with_timezone(&tz).date_naive()
}

/// Returns the current civil calendar date in `tz`.
pub fn today_in_tz(tz: Tz) -> NaiveDate {
    date_in_tz(Utc::now(), tz)
}

/// Resolves the first UTC instant of `date` in `tz` safely across DST transitions.
///
/// - Normal midnight: returns that exact instant.
/// - Ambiguous midnight within `date` (e.g. a `01:00 -> 00:00` fall-back fold):
///   returns the earlier occurrence.
/// - Nonexistent midnight (spring-forward gap or skipped date): returns the first
///   valid instant immediately following the gap.
/// - Midnight-crossing rollback (e.g. `America/Goose_Bay` on `2009-11-01`, where
///   `00:01` rolled back into `2009-10-31` and split both dates into non-contiguous
///   intervals): returns `None` so callers never misclassify instants across a
///   single half-open range.
pub fn start_of_day_in_tz(date: NaiveDate, tz: Tz) -> Option<DateTime<Utc>> {
    let midnight = date.and_hms_opt(0, 0, 0)?;
    match tz.from_local_datetime(&midnight) {
        LocalResult::Single(dt) => Some(dt.with_timezone(&Utc)),
        LocalResult::Ambiguous(earliest, latest) => {
            let before_latest = latest
                .with_timezone(&Utc)
                .checked_sub_signed(chrono::Duration::seconds(1))?;
            if before_latest.with_timezone(&tz).date_naive() < date {
                return None;
            }
            Some(earliest.with_timezone(&Utc))
        }
        LocalResult::None => chrono_tz::GapInfo::new(&midnight, &tz)
            .and_then(|gap| gap.end)
            .map(|dt| dt.with_timezone(&Utc)),
    }
}

/// Computes the half-open UTC bounds `[start_utc, end_utc)` for `date` in `tz`.
///
/// Returns `None` when `date` or its following calendar date cannot be represented
/// as a single contiguous UTC interval (for example `NaiveDate::MAX` or a date split
/// by a midnight-crossing clock rollback).
pub fn civil_day_bounds(date: NaiveDate, tz: Tz) -> Option<CivilDayBounds> {
    let start_utc = start_of_day_in_tz(date, tz)?;
    let next_date = date.succ_opt()?;
    let end_utc = start_of_day_in_tz(next_date, tz)?;
    Some(CivilDayBounds {
        date,
        start_utc,
        end_utc,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn utc(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, min, s).unwrap()
    }

    #[test]
    fn validates_and_rejects_timezone_names() {
        assert_eq!(validate_timezone("UTC").unwrap(), "UTC");
        assert_eq!(
            validate_timezone("  America/Los_Angeles ").unwrap(),
            "America/Los_Angeles"
        );
        assert_eq!(validate_timezone("US/Pacific").unwrap(), "US/Pacific");

        for invalid in [
            "",
            "   ",
            "Local",
            "local",
            "LOCAL",
            "america/los_angeles",
            "Mars/Olympus_Mons",
            "EST5EDT_BOGUS",
            ":/etc/localtime",
            "UTC\n",
            &"A".repeat(MAX_TIMEZONE_LEN + 1),
        ] {
            assert!(
                parse_timezone(invalid).is_err(),
                "expected '{invalid}' to be rejected"
            );
        }
    }

    #[test]
    fn computes_civil_date_across_dateline() {
        // 2026-06-15 10:30 UTC is already 2026-06-16 in Kiritimati (+14) and still 2026-06-14 in Pago Pago (-11).
        let instant = utc(2026, 6, 15, 10, 30, 0);
        assert_eq!(
            date_in_tz(instant, chrono_tz::UTC),
            NaiveDate::from_ymd_opt(2026, 6, 15).unwrap()
        );
        assert_eq!(
            date_in_tz(instant, chrono_tz::Pacific::Kiritimati),
            NaiveDate::from_ymd_opt(2026, 6, 16).unwrap()
        );
        assert_eq!(
            date_in_tz(instant, chrono_tz::Pacific::Pago_Pago),
            NaiveDate::from_ymd_opt(2026, 6, 14).unwrap()
        );
    }

    #[test]
    fn handles_spring_forward_and_fall_back_day_lengths() {
        let ny = chrono_tz::America::New_York;

        // 2026-03-08: spring forward (23-hour day)
        let spring = civil_day_bounds(NaiveDate::from_ymd_opt(2026, 3, 8).unwrap(), ny).unwrap();
        assert_eq!(spring.start_utc, utc(2026, 3, 8, 5, 0, 0));
        assert_eq!(spring.end_utc, utc(2026, 3, 9, 4, 0, 0));
        assert_eq!(spring.end_utc - spring.start_utc, Duration::hours(23));

        // 2026-11-01: fall back (25-hour day)
        let fall = civil_day_bounds(NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(), ny).unwrap();
        assert_eq!(fall.start_utc, utc(2026, 11, 1, 4, 0, 0));
        assert_eq!(fall.end_utc, utc(2026, 11, 2, 5, 0, 0));
        assert_eq!(fall.end_utc - fall.start_utc, Duration::hours(25));

        // Adjacent days form a contiguous partition with no gap or overlap.
        let next = civil_day_bounds(NaiveDate::from_ymd_opt(2026, 11, 2).unwrap(), ny).unwrap();
        assert_eq!(fall.end_utc, next.start_utc);
    }

    #[test]
    fn handles_30_minute_dst_transition() {
        // Australia/Lord_Howe shifts by 30 minutes (UTC+11 -> UTC+10:30 on 2026-04-05).
        let lh = chrono_tz::Australia::Lord_Howe;
        let bounds = civil_day_bounds(NaiveDate::from_ymd_opt(2026, 4, 5).unwrap(), lh).unwrap();
        assert_eq!(
            bounds.end_utc - bounds.start_utc,
            Duration::hours(24) + Duration::minutes(30)
        );
    }

    #[test]
    fn handles_midnight_dst_gap_and_fold() {
        // America/Havana springs forward at 00:00 -> 01:00 on 2026-03-08 (nonexistent midnight).
        let havana = chrono_tz::America::Havana;
        let gap_day =
            civil_day_bounds(NaiveDate::from_ymd_opt(2026, 3, 8).unwrap(), havana).unwrap();
        assert_eq!(gap_day.start_utc, utc(2026, 3, 8, 5, 0, 0));
        assert_eq!(gap_day.end_utc, utc(2026, 3, 9, 4, 0, 0));
        assert_eq!(gap_day.end_utc - gap_day.start_utc, Duration::hours(23));

        // America/Havana falls back 01:00 -> 00:00 on 2026-11-01 (ambiguous 00:00 midnight;
        // earlier occurrence is UTC-4 -> 04:00Z).
        let fold_day =
            civil_day_bounds(NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(), havana).unwrap();
        assert_eq!(fold_day.start_utc, utc(2026, 11, 1, 4, 0, 0));
        assert_eq!(fold_day.end_utc, utc(2026, 11, 2, 5, 0, 0));
        assert_eq!(fold_day.end_utc - fold_day.start_utc, Duration::hours(25));

        let prev_day =
            civil_day_bounds(NaiveDate::from_ymd_opt(2026, 10, 31).unwrap(), havana).unwrap();
        assert_eq!(prev_day.end_utc, fold_day.start_utc);
    }

    #[test]
    fn handles_skipped_dateline_date_and_max_date() {
        // Pacific/Apia skipped 2011-12-30 entirely when crossing the International Date Line.
        let apia = chrono_tz::Pacific::Apia;
        let skipped =
            civil_day_bounds(NaiveDate::from_ymd_opt(2011, 12, 30).unwrap(), apia).unwrap();
        assert_eq!(skipped.start_utc, skipped.end_utc);
        assert_eq!(skipped.start_utc, utc(2011, 12, 30, 10, 0, 0));

        let before =
            civil_day_bounds(NaiveDate::from_ymd_opt(2011, 12, 29).unwrap(), apia).unwrap();
        let after = civil_day_bounds(NaiveDate::from_ymd_opt(2011, 12, 31).unwrap(), apia).unwrap();
        assert_eq!(before.end_utc, skipped.start_utc);
        assert_eq!(skipped.end_utc, after.start_utc);

        // NaiveDate::MAX has no successor, so civil_day_bounds returns None instead of panicking.
        assert!(civil_day_bounds(NaiveDate::MAX, chrono_tz::UTC).is_none());
    }

    #[test]
    fn rejects_non_contiguous_dates_split_by_midnight_crossing_rollback() {
        // In America/Goose_Bay on 2009-11-01, the clock rolled back at 00:01 ADT -> 23:01 AST
        // on 2009-10-31, splitting both 2009-10-31 and 2009-11-01 into two disjoint intervals.
        let goose_bay = chrono_tz::America::Goose_Bay;
        assert_eq!(
            date_in_tz(utc(2009, 11, 1, 3, 0, 30), goose_bay),
            NaiveDate::from_ymd_opt(2009, 11, 1).unwrap()
        );
        assert_eq!(
            date_in_tz(utc(2009, 11, 1, 3, 30, 0), goose_bay),
            NaiveDate::from_ymd_opt(2009, 10, 31).unwrap()
        );
        assert_eq!(
            date_in_tz(utc(2009, 11, 1, 4, 0, 0), goose_bay),
            NaiveDate::from_ymd_opt(2009, 11, 1).unwrap()
        );

        assert!(
            civil_day_bounds(NaiveDate::from_ymd_opt(2009, 10, 31).unwrap(), goose_bay).is_none()
        );
        assert!(
            civil_day_bounds(NaiveDate::from_ymd_opt(2009, 11, 1).unwrap(), goose_bay).is_none()
        );
        // Adjacent unaffected dates still produce valid bounds.
        assert!(
            civil_day_bounds(NaiveDate::from_ymd_opt(2009, 10, 30).unwrap(), goose_bay).is_some()
        );
        assert!(
            civil_day_bounds(NaiveDate::from_ymd_opt(2009, 11, 2).unwrap(), goose_bay).is_some()
        );
    }
}
