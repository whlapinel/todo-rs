use chrono::{NaiveDate, TimeZone, Utc};
use todo_client::primitives::DateTime;

pub fn parse_date(s: &str) -> Result<DateTime, String> {
    if let Ok(secs) = s.parse::<i64>() {
        return Ok(DateTime::from_secs(secs));
    }
    NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .map(|d| {
            let ts = Utc
                .from_utc_datetime(&d.and_hms_opt(0, 0, 0).unwrap())
                .timestamp();
            DateTime::from_secs(ts)
        })
        .map_err(|_| format!("invalid date '{s}' — use YYYY-MM-DD or a Unix timestamp"))
}

/// This machine's timezone offset in the JS `getTimezoneOffset()` convention the server
/// expects (minutes to add to local time to reach UTC, so positive behind UTC).
pub fn local_tz_offset_minutes() -> i32 {
    -chrono::Local::now().offset().local_minus_utc() / 60
}

/// The local offset in effect *at* `secs`, same convention as `local_tz_offset_minutes`.
/// What to send alongside a series anchor: the server judges the anchor's local day with
/// one fixed offset, so it has to be the offset the anchor itself was built with. Today's
/// offset would put a winter 23:59:59 anchor into the next day once summer time is in
/// effect, and the snap would then skip a whole occurrence.
pub fn tz_offset_minutes_at(secs: i64) -> i32 {
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|dt| -dt.with_timezone(&chrono::Local).offset().local_minus_utc() / 60)
        .unwrap_or_else(local_tz_offset_minutes)
}

/// A series anchor: a Unix timestamp as-is, or a bare `YYYY-MM-DD` read as *local* time at
/// the same default the web series form uses: 23:59:59 for a task series (its anchor is a
/// due date) and 00:00 for an event series. `parse_date` reads a bare date as UTC midnight,
/// which behind UTC is the previous local day, and the server snaps the anchor onto the
/// recurrence by local day ("is this a 2nd Sunday?"), so that would land a day off.
pub fn parse_series_anchor(s: &str, is_task: bool) -> Result<DateTime, String> {
    if let Ok(secs) = s.parse::<i64>() {
        return Ok(DateTime::from_secs(secs));
    }
    let date = NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .map_err(|_| format!("invalid date '{s}' — use YYYY-MM-DD or a Unix timestamp"))?;
    let time = if is_task {
        chrono::NaiveTime::from_hms_opt(23, 59, 59)
    } else {
        chrono::NaiveTime::from_hms_opt(0, 0, 0)
    }
    .expect("valid constant time");
    // `earliest` resolves a DST-ambiguous local time; a time that doesn't exist locally (a
    // spring-forward gap) falls back to reading it as UTC rather than failing.
    let ts = chrono::Local
        .from_local_datetime(&date.and_time(time))
        .earliest()
        .map(|dt| dt.timestamp())
        .unwrap_or_else(|| Utc.from_utc_datetime(&date.and_time(time)).timestamp());
    Ok(DateTime::from_secs(ts))
}

pub fn fmt_date(dt: &DateTime) -> String {
    if dt.secs() == 0 {
        return "-".to_string();
    }
    chrono::DateTime::from_timestamp(dt.secs(), 0)
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "-".to_string())
}

pub fn fmt_date_opt(dt: Option<&DateTime>) -> String {
    dt.map(fmt_date).unwrap_or_else(|| "-".into())
}

pub fn unwrap_or_exit<T, E: std::error::Error>(result: Result<T, E>, action: &str) -> T {
    result.unwrap_or_else(|e| {
        eprintln!(
            "error: {action} failed: {}",
            todo_client::error::DisplayErrorContext(e)
        );
        std::process::exit(1);
    })
}

pub fn require_user(user: Option<String>) -> String {
    user.unwrap_or_else(|| {
        eprintln!("error: no user ID — set one with `prl config set-user <id>` or pass --user");
        std::process::exit(1);
    })
}

#[cfg(test)]
mod series_anchor_tests {
    use super::*;
    use chrono::{Local, Timelike};

    fn local(dt: &DateTime) -> chrono::DateTime<Local> {
        chrono::DateTime::from_timestamp(dt.secs(), 0)
            .unwrap()
            .with_timezone(&Local)
    }

    #[test]
    fn bare_date_is_the_local_day_at_the_kinds_default_time() {
        let task = local(&parse_series_anchor("2027-01-10", true).unwrap());
        assert_eq!(
            task.date_naive(),
            NaiveDate::from_ymd_opt(2027, 1, 10).unwrap()
        );
        assert_eq!((task.hour(), task.minute(), task.second()), (23, 59, 59));

        let event = local(&parse_series_anchor("2027-01-10", false).unwrap());
        assert_eq!(
            event.date_naive(),
            NaiveDate::from_ymd_opt(2027, 1, 10).unwrap()
        );
        assert_eq!((event.hour(), event.minute()), (0, 0));
    }

    #[test]
    fn unix_timestamp_passes_through_and_junk_is_rejected() {
        assert_eq!(
            parse_series_anchor("1700000000", true).unwrap().secs(),
            1_700_000_000
        );
        assert!(parse_series_anchor("next sunday", true).is_err());
    }

    #[test]
    fn offset_at_the_anchor_keeps_it_on_its_local_day() {
        // The server's view: shift by the sent offset, then read the date. Using the
        // anchor's own offset must give back the typed date whatever the season.
        for date in ["2027-01-10", "2027-07-11"] {
            let anchor = parse_series_anchor(date, true).unwrap();
            let offset = tz_offset_minutes_at(anchor.secs());
            let server_local = chrono::DateTime::from_timestamp(anchor.secs(), 0).unwrap()
                - chrono::Duration::minutes(offset as i64);
            assert_eq!(server_local.date_naive().to_string(), date);
        }
    }
}
