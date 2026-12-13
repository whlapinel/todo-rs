use chrono::{DateTime, Datelike, Duration, Months, NaiveDate, Utc, Weekday};
use rrule::{Frequency, NWeekday, RRule, RRuleSet, Tz};

#[derive(Debug, Clone)]
pub enum RecurrenceUnit {
    Days,
    Weeks,
    Months,
    Years,
    MonthlyDay(u32),
    /// The Nth `Weekday` of every month: `1..=5`, or `-1` for "last" — the same signed
    /// convention as RRULE's `BYDAY` (`2SU`, `-1FR`), so `to_rrule` passes it through
    /// unchanged. A `5` skips months that have only four of that weekday rather than
    /// clamping, which is what RRULE does too.
    MonthlyWeekday(i8, Weekday),
    WeeklyDay(Weekday),
}

#[derive(Debug, Clone)]
pub struct RecurrenceRule {
    pub unit: RecurrenceUnit,
    pub count: u32,
    pub raw: String,
    pub time_override: Option<(u8, u8)>, // (hour 0-23, minute 0-59) in local time
}

fn strip_time_suffix(s: &str) -> (&str, Option<(u8, u8)>) {
    if let Some(at_pos) = s.rfind(" at ") {
        let time_part = s[at_pos + 4..].trim();
        if let Some(hm) = parse_time_str(time_part) {
            return (&s[..at_pos], Some(hm));
        }
    }
    (s, None)
}

fn parse_time_str(s: &str) -> Option<(u8, u8)> {
    if s == "noon" {
        return Some((12, 0));
    }
    if s == "midnight" {
        return Some((0, 0));
    }
    let (s, pm) = if let Some(t) = s.strip_suffix("pm") {
        (t, true)
    } else {
        let t = s.strip_suffix("am")?;
        (t, false)
    };
    let (h_str, m_str) = if let Some(colon) = s.find(':') {
        (&s[..colon], &s[colon + 1..])
    } else {
        (s, "0")
    };
    let h: u8 = h_str.parse().ok()?;
    let m: u8 = m_str.parse().ok()?;
    if h > 12 || m > 59 {
        return None;
    }
    let h24 = if pm {
        if h == 12 { 12 } else { h + 12 }
    } else {
        if h == 12 { 0 } else { h }
    };
    Some((h24, m))
}

impl RecurrenceRule {
    /// The one spelling of this rule that gets persisted, so "Daily", "every day" and
    /// "every 1 days" don't end up as three different-looking strings meaning the same
    /// thing. Always re-parses to an equivalent rule.
    pub fn canonical(&self) -> String {
        let suffix = |n: u32| match (n % 100, n % 10) {
            (11..=13, _) => "th",
            (_, 1) => "st",
            (_, 2) => "nd",
            (_, 3) => "rd",
            _ => "th",
        };
        let plural = |n: u32, unit: &str| {
            if n == 1 {
                format!("every {unit}")
            } else {
                format!("every {n} {unit}s")
            }
        };
        let base = match &self.unit {
            RecurrenceUnit::Days => plural(self.count, "day"),
            RecurrenceUnit::Weeks => plural(self.count, "week"),
            RecurrenceUnit::Months => plural(self.count, "month"),
            RecurrenceUnit::Years => plural(self.count, "year"),
            RecurrenceUnit::MonthlyDay(d) => {
                format!("every month on the {d}{}", suffix(*d))
            }
            RecurrenceUnit::WeeklyDay(w) => format!("every {}", weekday_name(*w)),
            RecurrenceUnit::MonthlyWeekday(-1, w) => {
                format!("every month on the last {}", weekday_name(*w))
            }
            RecurrenceUnit::MonthlyWeekday(n, w) => {
                let n = *n as u32;
                format!("every month on the {n}{} {}", suffix(n), weekday_name(*w))
            }
        };
        match self.time_override {
            Some((h, m)) => {
                let (h12, ampm) = match h {
                    0 => (12, "am"),
                    1..=11 => (h, "am"),
                    12 => (12, "pm"),
                    _ => (h - 12, "pm"),
                };
                if m == 0 {
                    format!("{base} at {h12}{ampm}")
                } else {
                    format!("{base} at {h12}:{m:02}{ampm}")
                }
            }
            None => base,
        }
    }
}

pub fn parse(s: &str) -> Result<RecurrenceRule, String> {
    let s = s.trim().to_lowercase();
    let (base, time_override) = strip_time_suffix(&s);
    let base = base.trim();

    // Checked before the "every month on the Nth" branch below, which shares its prefix.
    if let Some(unit) = parse_monthly_weekday(base) {
        return Ok(RecurrenceRule {
            unit,
            count: 1,
            raw: s,
            time_override,
        });
    }

    if let Some(rest) = base.strip_prefix("every month on the ") {
        // Only an ordinal suffix may follow the number. Trimming every trailing non-digit
        // would read a misspelled weekday ("2nd funday") as day 2 instead of an error.
        let digits = ["st", "nd", "rd", "th"]
            .iter()
            .find_map(|sfx| rest.strip_suffix(sfx))
            .unwrap_or(rest);
        let day: u32 = digits.parse().map_err(|_| {
            format!(
                "\"{rest}\" in \"{s}\" isn't a day of the month or a weekday of the \
                     month — try e.g. \"15th\", \"2nd sunday\" or \"last friday\""
            )
        })?;
        if !(1..=31).contains(&day) {
            return Err(format!("day {day} out of range in \"{s}\""));
        }
        return Ok(RecurrenceRule {
            unit: RecurrenceUnit::MonthlyDay(day),
            count: 1,
            raw: s,
            time_override,
        });
    }

    if let Some(weekday) = base
        .strip_prefix("every ")
        .and_then(|w| parse_weekday(w.trim()))
    {
        return Ok(RecurrenceRule {
            unit: RecurrenceUnit::WeeklyDay(weekday),
            count: 1,
            raw: s,
            time_override,
        });
    }

    if base == "every day" || base == "daily" {
        return Ok(RecurrenceRule {
            unit: RecurrenceUnit::Days,
            count: 1,
            raw: s,
            time_override,
        });
    }
    if let Some(n) = extract_n(base, "days") {
        return Ok(RecurrenceRule {
            unit: RecurrenceUnit::Days,
            count: n,
            raw: s,
            time_override,
        });
    }

    if base == "every week" || base == "weekly" {
        return Ok(RecurrenceRule {
            unit: RecurrenceUnit::Weeks,
            count: 1,
            raw: s,
            time_override,
        });
    }
    if let Some(n) = extract_n(base, "weeks") {
        return Ok(RecurrenceRule {
            unit: RecurrenceUnit::Weeks,
            count: n,
            raw: s,
            time_override,
        });
    }

    if base == "every month" || base == "monthly" {
        return Ok(RecurrenceRule {
            unit: RecurrenceUnit::Months,
            count: 1,
            raw: s,
            time_override,
        });
    }
    if let Some(n) = extract_n(base, "months") {
        return Ok(RecurrenceRule {
            unit: RecurrenceUnit::Months,
            count: n,
            raw: s,
            time_override,
        });
    }

    if base == "every year" || base == "yearly" || base == "annually" {
        return Ok(RecurrenceRule {
            unit: RecurrenceUnit::Years,
            count: 1,
            raw: s,
            time_override,
        });
    }
    if let Some(n) = extract_n(base, "years") {
        return Ok(RecurrenceRule {
            unit: RecurrenceUnit::Years,
            count: n,
            raw: s,
            time_override,
        });
    }

    Err(format!(
        "unrecognized recurrence \"{s}\". Supported: \
        \"every N days/weeks/months/years\", \
        \"every month on the Nth\", \
        \"every month on the 2nd sunday\" / \"last friday of the month\", \
        \"every [weekday]\", optionally followed by \"at H:MMam/pm\""
    ))
}

fn extract_n(s: &str, unit: &str) -> Option<u32> {
    let unit_singular = unit.strip_suffix('s').unwrap_or(unit);
    for prefix in &["every "] {
        if let Some(rest) = s.strip_prefix(prefix) {
            let parts: Vec<&str> = rest.splitn(2, ' ').collect();
            if parts.len() == 2
                && let Some(n) = parts[0].parse::<u32>().ok().filter(|n| *n > 0)
                && (parts[1] == unit || parts[1] == unit_singular)
            {
                return Some(n);
            }
        }
    }
    None
}

fn parse_weekday(s: &str) -> Option<Weekday> {
    match s {
        "monday" | "mon" => Some(Weekday::Mon),
        "tuesday" | "tue" => Some(Weekday::Tue),
        "wednesday" | "wed" => Some(Weekday::Wed),
        "thursday" | "thu" => Some(Weekday::Thu),
        "friday" | "fri" => Some(Weekday::Fri),
        "saturday" | "sat" => Some(Weekday::Sat),
        "sunday" | "sun" => Some(Weekday::Sun),
        _ => None,
    }
}

fn weekday_name(w: Weekday) -> &'static str {
    match w {
        Weekday::Mon => "monday",
        Weekday::Tue => "tuesday",
        Weekday::Wed => "wednesday",
        Weekday::Thu => "thursday",
        Weekday::Fri => "friday",
        Weekday::Sat => "saturday",
        Weekday::Sun => "sunday",
    }
}

/// `1`–`5` for "1st"/"first" through "5th"/"fifth", `-1` for "last".
fn parse_ordinal(s: &str) -> Option<i8> {
    match s {
        "1st" | "first" => Some(1),
        "2nd" | "second" => Some(2),
        "3rd" | "third" => Some(3),
        "4th" | "fourth" => Some(4),
        "5th" | "fifth" => Some(5),
        "last" => Some(-1),
        _ => None,
    }
}

/// Recognizes an "Nth weekday of the month" phrase in any of its common spellings:
///
/// - `every month on the 2nd sunday`, `monthly on the third friday` (prefix form)
/// - `last friday of the month`, `the 1st monday of every month` (suffix form)
///
/// A monthly marker (the prefix or the suffix) is required, so a bare "every 2nd monday"
/// is rejected rather than guessed at — it reads just as naturally as "every other week".
fn parse_monthly_weekday(base: &str) -> Option<RecurrenceUnit> {
    const PREFIXES: [&str; 2] = ["every month on the ", "monthly on the "];
    const SUFFIXES: [&str; 3] = [" of the month", " of every month", " of each month"];

    let core = if let Some(rest) = PREFIXES.iter().find_map(|p| base.strip_prefix(p)) {
        rest
    } else {
        let rest = SUFFIXES.iter().find_map(|sfx| base.strip_suffix(sfx))?;
        let rest = rest.strip_prefix("every ").unwrap_or(rest);
        rest.strip_prefix("the ").unwrap_or(rest)
    };

    let (ordinal, weekday) = core.split_once(' ')?;
    Some(RecurrenceUnit::MonthlyWeekday(
        parse_ordinal(ordinal)?,
        parse_weekday(weekday.trim())?,
    ))
}

/// One step forward from `reference`, per `rule` — never clamps to be after `Utc::now()`,
/// so it can legitimately return a date in the past. This is the primitive a Task-typed
/// `item_series`' "current occurrence" is derived from (see
/// docs/recurring-events-virtual-occurrences-rough-plan.md's Stage 9): a backlogged
/// series needs its next unsettled occurrence to actually surface as "current," not be
/// silently skipped past — the retired legacy single-row recurrence mechanism's own
/// `next_date` used to do exactly that clamping/skipping, which is why this doesn't.
pub fn advance_once(
    rule: &RecurrenceRule,
    reference: DateTime<Utc>,
    tz_offset_minutes: i32,
) -> DateTime<Utc> {
    advance(rule, reference, tz_offset_minutes)
}

/// One step backward from `reference`, per `rule` — `advance_once`'s mirror, used to
/// restore a Task-typed `item_series`' cursor when uncompleting its most recently
/// completed occurrence (`service::item_series::record_task_uncompletion`). An exact
/// inverse of `advance_once` for `Days`/`Weeks`/`Months`/`Years`/`WeeklyDay`/`MonthlyWeekday`, but not
/// guaranteed for `MonthlyDay` across months of different lengths (e.g. day 31: Jan →
/// Feb clamps to 28, and Feb → Mar does not un-clamp back to 31) — a narrow,
/// pre-existing limitation of this module's clamping semantics (see `to_rrule`'s doc
/// comment), not something this function tries to solve.
pub fn retreat_once(
    rule: &RecurrenceRule,
    reference: DateTime<Utc>,
    tz_offset_minutes: i32,
) -> DateTime<Utc> {
    retreat(rule, reference, tz_offset_minutes)
}

/// Shift a UTC instant into "local wall-clock time stored as UTC", so calendar arithmetic
/// (which weekday, which day-of-month, which time of day) is evaluated against the
/// submitter's date rather than the UTC one. Without it, an end-of-day local deadline in a
/// zone behind UTC is already the *next* UTC day, and "every sunday" landed on the
/// preceding local day. `tz_offset_minutes` follows JavaScript's `getTimezoneOffset()`
/// (UTC = local + offset).
fn to_local(dt: DateTime<Utc>, tz_offset_minutes: i32) -> DateTime<Utc> {
    dt - Duration::minutes(tz_offset_minutes as i64)
}

fn from_local(dt: DateTime<Utc>, tz_offset_minutes: i32) -> DateTime<Utc> {
    dt + Duration::minutes(tz_offset_minutes as i64)
}

fn with_local_time(dt: DateTime<Utc>, time_override: Option<(u8, u8)>) -> DateTime<Utc> {
    use chrono::Timelike;
    match time_override {
        Some((h, m)) => dt
            .with_hour(h as u32)
            .and_then(|d| d.with_minute(m as u32))
            .unwrap_or(dt),
        None => dt,
    }
}

fn advance(rule: &RecurrenceRule, from: DateTime<Utc>, tz_offset_minutes: i32) -> DateTime<Utc> {
    let from = to_local(from, tz_offset_minutes);
    let next = match &rule.unit {
        RecurrenceUnit::Days => from + Duration::days(rule.count as i64),
        RecurrenceUnit::Weeks => from + Duration::weeks(rule.count as i64),
        RecurrenceUnit::Months => from + Months::new(rule.count),
        RecurrenceUnit::Years => from + Months::new(rule.count * 12),
        RecurrenceUnit::MonthlyDay(day) => next_month_day(from, *day),
        RecurrenceUnit::WeeklyDay(weekday) => next_weekday(from, *weekday),
        RecurrenceUnit::MonthlyWeekday(n, weekday) => next_month_weekday(from, *n, *weekday),
    };
    from_local(with_local_time(next, rule.time_override), tz_offset_minutes)
}

fn retreat(rule: &RecurrenceRule, from: DateTime<Utc>, tz_offset_minutes: i32) -> DateTime<Utc> {
    let from = to_local(from, tz_offset_minutes);
    let prev = match &rule.unit {
        RecurrenceUnit::Days => from - Duration::days(rule.count as i64),
        RecurrenceUnit::Weeks => from - Duration::weeks(rule.count as i64),
        RecurrenceUnit::Months => from - Months::new(rule.count),
        RecurrenceUnit::Years => from - Months::new(rule.count * 12),
        RecurrenceUnit::MonthlyDay(day) => prev_month_day(from, *day),
        RecurrenceUnit::WeeklyDay(weekday) => prev_weekday(from, *weekday),
        RecurrenceUnit::MonthlyWeekday(n, weekday) => prev_month_weekday(from, *n, *weekday),
    };
    from_local(with_local_time(prev, rule.time_override), tz_offset_minutes)
}

/// Build an `rrule` crate `RRuleSet` equivalent to `rule`, anchored at `anchor`.
///
/// `MonthlyDay(31)` maps to `by_month_day(-1)` ("last day of month"), an exact match for
/// today's clamping behavior since 31 always clamps to the month's last day. `MonthlyDay(29)`
/// and `MonthlyDay(30)` map to their literal day number instead, which means RRULE's native
/// semantics apply: a February that's too short for that day is skipped entirely, rather than
/// clamped to Feb 28/29 the way `next_month_day` does. That's an intentional, narrow behavior
/// difference from `next_date`/`advance` above (see docs/recurring-events-virtual-occurrences-rough-plan.md).
fn to_rrule(
    rule: &RecurrenceRule,
    anchor: DateTime<Utc>,
    tz_offset_minutes: i32,
) -> Result<RRuleSet, String> {
    // The rule is evaluated in local wall-clock time (see `to_local`); the caller shifts
    // the resulting dates back.
    let dt_start_utc = with_local_time(to_local(anchor, tz_offset_minutes), rule.time_override);
    let dt_start = dt_start_utc.with_timezone(&Tz::UTC);

    let interval = u16::try_from(rule.count).unwrap_or(u16::MAX);
    let rrule = match &rule.unit {
        RecurrenceUnit::Days => RRule::new(Frequency::Daily).interval(interval),
        RecurrenceUnit::Weeks => RRule::new(Frequency::Weekly).interval(interval),
        RecurrenceUnit::Months => RRule::new(Frequency::Monthly).interval(interval),
        RecurrenceUnit::Years => RRule::new(Frequency::Yearly).interval(interval),
        RecurrenceUnit::MonthlyDay(day) => {
            let month_day = if *day == 31 { -1 } else { *day as i8 };
            RRule::new(Frequency::Monthly).by_month_day(vec![month_day])
        }
        RecurrenceUnit::WeeklyDay(weekday) => {
            RRule::new(Frequency::Weekly).by_weekday(vec![NWeekday::Every(*weekday)])
        }
        RecurrenceUnit::MonthlyWeekday(n, weekday) => {
            RRule::new(Frequency::Monthly).by_weekday(vec![NWeekday::Nth(i16::from(*n), *weekday)])
        }
    };

    rrule.build(dt_start).map_err(|e| e.to_string())
}

/// Compute every occurrence of `rule` (anchored at `anchor`) within `[range_start, range_end]`,
/// inclusive of both ends — including `anchor` itself if it falls in range and matches the
/// pattern. This differs deliberately from `next_date`'s strictly-after-`reference` semantics:
/// `next_date` answers "what's next" for a single completed item, while this answers "what
/// occurrences exist in this window" for browsing/display, where the first occurrence landing
/// in the window should show up. On an internal `rrule` build failure (e.g. a degenerate rule
/// like "every 0 days", which `parse()` doesn't currently reject), returns an empty `Vec`
/// rather than panicking — no caller exists yet, so there's nothing to propagate an error to.
pub fn occurrences_between(
    rule: &RecurrenceRule,
    anchor: DateTime<Utc>,
    range_start: DateTime<Utc>,
    range_end: DateTime<Utc>,
    tz_offset_minutes: i32,
) -> Vec<DateTime<Utc>> {
    let Ok(rrule_set) = to_rrule(rule, anchor, tz_offset_minutes) else {
        return Vec::new();
    };
    rrule_set
        .after(to_local(range_start, tz_offset_minutes).with_timezone(&Tz::UTC))
        .before(to_local(range_end, tz_offset_minutes).with_timezone(&Tz::UTC))
        .all(u16::MAX)
        .dates
        .into_iter()
        .map(|d| from_local(d.with_timezone(&Utc), tz_offset_minutes))
        .collect()
}

/// The first occurrence of `rule` on or after the start of `anchor`'s local day — or
/// `anchor` unchanged when there's none in the next two years, which no parseable rule
/// produces.
///
/// Exists because `occurrences_between` only yields `anchor` when it matches the pattern
/// (Jan 1 is not an occurrence of "every month on the 2nd sunday", nor of "every day at
/// 8am" if it's 9am). Measuring from the start of the local day rather than from `anchor`
/// itself keeps a time-of-day override's earlier slot on the same day ("every day at 8am"
/// anchored at 9pm snaps to 8am that day, not the next).
pub fn first_on_or_after(
    rule: &RecurrenceRule,
    anchor: DateTime<Utc>,
    tz_offset_minutes: i32,
) -> DateTime<Utc> {
    use chrono::Timelike;
    let local = to_local(anchor, tz_offset_minutes);
    let local_midnight = local
        .with_hour(0)
        .and_then(|d| d.with_minute(0))
        .and_then(|d| d.with_second(0))
        .and_then(|d| d.with_nanosecond(0))
        .unwrap_or(local);
    let day_start = from_local(local_midnight, tz_offset_minutes);
    occurrences_between(
        rule,
        anchor,
        day_start,
        anchor + Duration::days(731),
        tz_offset_minutes,
    )
    .first()
    .copied()
    .unwrap_or(anchor)
}

fn next_month_day(from: DateTime<Utc>, day: u32) -> DateTime<Utc> {
    let next_month = from + Months::new(1);
    let days_in_month = days_in_month(next_month.year(), next_month.month());
    let clamped = day.min(days_in_month);
    next_month.with_day(clamped).unwrap_or(next_month)
}

fn prev_month_day(from: DateTime<Utc>, day: u32) -> DateTime<Utc> {
    let prev_month = from - Months::new(1);
    let days_in_month = days_in_month(prev_month.year(), prev_month.month());
    let clamped = day.min(days_in_month);
    prev_month.with_day(clamped).unwrap_or(prev_month)
}

fn next_weekday(from: DateTime<Utc>, weekday: Weekday) -> DateTime<Utc> {
    let mut d = from + Duration::days(1);
    while d.weekday() != weekday {
        d += Duration::days(1);
    }
    d
}

fn prev_weekday(from: DateTime<Utc>, weekday: Weekday) -> DateTime<Utc> {
    let mut d = from - Duration::days(1);
    while d.weekday() != weekday {
        d -= Duration::days(1);
    }
    d
}

/// The `n`th `weekday` of `year`-`month` (`-1` = last), or `None` when the month doesn't
/// have one (a 5th weekday in a four-week month).
fn nth_weekday_of_month(year: i32, month: u32, n: i8, weekday: Weekday) -> Option<NaiveDate> {
    if n == -1 {
        let mut d = NaiveDate::from_ymd_opt(year, month, days_in_month(year, month))?;
        while d.weekday() != weekday {
            d = d.pred_opt()?;
        }
        return Some(d);
    }
    NaiveDate::from_weekday_of_month_opt(year, month, weekday, u8::try_from(n).ok()?)
}

/// The first `n`th-`weekday` date strictly after `from`'s date, keeping `from`'s time of
/// day. Searches from `from`'s own month, so an off-pattern anchor (Jan 1 for "2nd
/// sunday") lands on that same month's occurrence rather than skipping it. Twelve months
/// of lookahead always suffices — even a 5th weekday occurs at least every few months.
fn next_month_weekday(from: DateTime<Utc>, n: i8, weekday: Weekday) -> DateTime<Utc> {
    let start = from.date_naive().with_day(1).unwrap_or(from.date_naive());
    (0..=12)
        .filter_map(|i| start.checked_add_months(Months::new(i)))
        .filter_map(|m| nth_weekday_of_month(m.year(), m.month(), n, weekday))
        .find(|d| *d > from.date_naive())
        .map(|d| d.and_time(from.time()).and_utc())
        .unwrap_or(from)
}

/// `next_month_weekday`'s mirror: the last occurrence strictly before `from`'s date.
fn prev_month_weekday(from: DateTime<Utc>, n: i8, weekday: Weekday) -> DateTime<Utc> {
    let start = from.date_naive().with_day(1).unwrap_or(from.date_naive());
    (0..=12)
        .filter_map(|i| start.checked_sub_months(Months::new(i)))
        .filter_map(|m| nth_weekday_of_month(m.year(), m.month(), n, weekday))
        .find(|d| *d < from.date_naive())
        .map(|d| d.and_time(from.time()).and_utc())
        .unwrap_or(from)
}

/// Set the time component of `dt` to 23:59:59 in the client's local timezone.
pub fn apply_end_of_day(dt: DateTime<Utc>, tz_offset_minutes: i32) -> DateTime<Utc> {
    use chrono::Timelike;
    // Shift into local time, set 23:59:59, then shift back to UTC.
    // This correctly handles the date changing when the offset crosses midnight.
    let offset = Duration::minutes(tz_offset_minutes as i64);
    let local = dt - offset;
    let local_eod = local
        .with_hour(23)
        .and_then(|d| d.with_minute(59))
        .and_then(|d| d.with_second(59))
        .unwrap_or(local);
    local_eod + offset
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (y, m) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    chrono::NaiveDate::from_ymd_opt(y, m, 1)
        .and_then(|d| d.pred_opt())
        .map(|d| d.day())
        .unwrap_or(28)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn dt(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    #[test]
    fn parse_every_3_days() {
        let r = parse("every 3 days").unwrap();
        assert!(matches!(r.unit, RecurrenceUnit::Days));
        assert_eq!(r.count, 3);
    }

    #[test]
    fn parse_monthly_day() {
        let r = parse("every month on the 15th").unwrap();
        assert!(matches!(r.unit, RecurrenceUnit::MonthlyDay(15)));
    }

    #[test]
    fn parse_weekday() {
        let r = parse("every Monday").unwrap();
        assert!(matches!(r.unit, RecurrenceUnit::WeeklyDay(Weekday::Mon)));
    }

    #[test]
    fn parse_with_time_suffix() {
        let r = parse("every 3 days at 8pm").unwrap();
        assert!(matches!(r.unit, RecurrenceUnit::Days));
        assert_eq!(r.count, 3);
        assert_eq!(r.time_override, Some((20, 0)));
    }

    #[test]
    fn parse_invalid() {
        assert!(parse("every purple").is_err());
    }

    #[test]
    fn occurrences_every_3_days() {
        let rule = parse("every 3 days").unwrap();
        let anchor = dt(2026, 1, 1, 9, 0);
        let result = occurrences_between(
            &rule,
            anchor,
            dt(2026, 1, 1, 0, 0),
            dt(2026, 1, 10, 23, 59),
            0,
        );
        assert_eq!(
            result,
            vec![
                dt(2026, 1, 1, 9, 0),
                dt(2026, 1, 4, 9, 0),
                dt(2026, 1, 7, 9, 0),
                dt(2026, 1, 10, 9, 0)
            ]
        );
    }

    #[test]
    fn occurrences_every_2_weeks_interval_spacing() {
        let rule = parse("every 2 weeks").unwrap();
        let anchor = dt(2026, 1, 5, 9, 0); // Monday
        let result = occurrences_between(&rule, anchor, anchor, dt(2026, 3, 1, 0, 0), 0);
        assert_eq!(
            result,
            vec![
                dt(2026, 1, 5, 9, 0),
                dt(2026, 1, 19, 9, 0),
                dt(2026, 2, 2, 9, 0),
                dt(2026, 2, 16, 9, 0),
            ]
        );
    }

    #[test]
    fn occurrences_every_month_on_the_1st() {
        let rule = parse("every month on the 1st").unwrap();
        let anchor = dt(2026, 1, 1, 9, 0);
        let result = occurrences_between(&rule, anchor, anchor, dt(2026, 4, 1, 0, 0), 0);
        assert_eq!(
            result,
            vec![
                dt(2026, 1, 1, 9, 0),
                dt(2026, 2, 1, 9, 0),
                dt(2026, 3, 1, 9, 0)
            ]
        );
    }

    #[test]
    fn occurrences_every_month_on_the_15th() {
        let rule = parse("every month on the 15th").unwrap();
        let anchor = dt(2026, 1, 15, 9, 0);
        let result = occurrences_between(&rule, anchor, anchor, dt(2026, 4, 15, 0, 0), 0);
        assert_eq!(
            result,
            vec![
                dt(2026, 1, 15, 9, 0),
                dt(2026, 2, 15, 9, 0),
                dt(2026, 3, 15, 9, 0),
            ]
        );
    }

    #[test]
    fn occurrences_every_month_on_the_28th() {
        let rule = parse("every month on the 28th").unwrap();
        let anchor = dt(2026, 1, 28, 9, 0);
        let result = occurrences_between(&rule, anchor, anchor, dt(2026, 4, 1, 0, 0), 0);
        assert_eq!(
            result,
            vec![
                dt(2026, 1, 28, 9, 0),
                dt(2026, 2, 28, 9, 0),
                dt(2026, 3, 28, 9, 0),
            ]
        );
    }

    /// Day 29 is never out of range for any month except non-leap February, where RRULE's
    /// native semantics skip the month entirely rather than clamping to the 28th like
    /// `next_month_day`/`advance` do — a deliberate, narrow behavior change (see `to_rrule`).
    #[test]
    fn occurrences_every_month_on_the_29th_skips_non_leap_february() {
        let rule = parse("every month on the 29th").unwrap();
        let anchor = dt(2026, 1, 29, 9, 0); // 2026 is not a leap year
        let result = occurrences_between(&rule, anchor, anchor, dt(2026, 4, 1, 0, 0), 0);
        assert_eq!(
            result,
            vec![dt(2026, 1, 29, 9, 0), dt(2026, 3, 29, 9, 0)] // no Feb 2026 occurrence
        );
    }

    #[test]
    fn occurrences_every_month_on_the_29th_includes_leap_february() {
        let rule = parse("every month on the 29th").unwrap();
        let anchor = dt(2028, 1, 29, 9, 0); // 2028 is a leap year
        let result = occurrences_between(&rule, anchor, anchor, dt(2028, 4, 1, 0, 0), 0);
        assert_eq!(
            result,
            vec![
                dt(2028, 1, 29, 9, 0),
                dt(2028, 2, 29, 9, 0),
                dt(2028, 3, 29, 9, 0)
            ]
        );
    }

    /// Day 30 clamps to Feb's last day today (`next_month_day`); via RRULE it skips February
    /// entirely instead, in every year (Feb never has 30 days) — same deliberate change as day 29.
    #[test]
    fn occurrences_every_month_on_the_30th_skips_february() {
        let rule = parse("every month on the 30th").unwrap();
        let anchor = dt(2026, 1, 30, 9, 0);
        let result = occurrences_between(&rule, anchor, anchor, dt(2026, 4, 1, 0, 0), 0);
        assert_eq!(
            result,
            vec![dt(2026, 1, 30, 9, 0), dt(2026, 3, 30, 9, 0)] // no Feb occurrence
        );
    }

    /// Day 31 always clamps to the month's last day today, in every month — so mapping it to
    /// RRULE's `by_month_day(-1)` ("last day of month") is an exact match, not an approximation.
    #[test]
    fn occurrences_every_month_on_the_31st_always_last_day() {
        let rule = parse("every month on the 31st").unwrap();
        let anchor = dt(2026, 1, 31, 9, 0);
        let result = occurrences_between(&rule, anchor, anchor, dt(2026, 5, 1, 0, 0), 0);
        assert_eq!(
            result,
            vec![
                dt(2026, 1, 31, 9, 0), // 31-day month: the 31st
                dt(2026, 2, 28, 9, 0), // Feb (non-leap): last day = 28th
                dt(2026, 3, 31, 9, 0), // 31-day month: the 31st
                dt(2026, 4, 30, 9, 0), // 30-day month: last day = 30th
            ]
        );
    }

    #[test]
    fn occurrences_every_weekday() {
        let rule = parse("every Monday").unwrap();
        // Anchor on a Wednesday: RRULE finds the next matching Monday forward from DTSTART,
        // it doesn't require DTSTART itself to already be a Monday.
        let anchor = dt(2026, 1, 7, 9, 0); // Wednesday
        let result = occurrences_between(&rule, anchor, anchor, dt(2026, 2, 1, 0, 0), 0);
        assert_eq!(
            result,
            vec![
                dt(2026, 1, 12, 9, 0),
                dt(2026, 1, 19, 9, 0),
                dt(2026, 1, 26, 9, 0),
            ]
        );
    }

    #[test]
    fn occurrences_inclusive_of_anchor_when_anchor_is_range_start() {
        let rule = parse("every week").unwrap();
        let anchor = dt(2026, 1, 5, 9, 0);
        let result = occurrences_between(&rule, anchor, anchor, anchor, 0);
        assert_eq!(result, vec![anchor]);
    }

    #[test]
    fn occurrences_empty_when_range_is_before_anchor() {
        let rule = parse("every day").unwrap();
        let anchor = dt(2026, 6, 1, 9, 0);
        let result = occurrences_between(
            &rule,
            anchor,
            dt(2026, 1, 1, 0, 0),
            dt(2026, 1, 31, 0, 0),
            0,
        );
        assert_eq!(result, Vec::<DateTime<Utc>>::new());
    }

    #[test]
    fn occurrences_time_override_applies_to_every_occurrence() {
        let rule = parse("every day at 8pm").unwrap();
        let anchor = dt(2026, 1, 1, 0, 0);
        // tz_offset_minutes = 300 (EST): local 20:00 + 300min offset = UTC 01:00.
        let result = occurrences_between(&rule, anchor, anchor, dt(2026, 1, 3, 23, 59), 300);
        assert_eq!(
            result,
            vec![
                dt(2026, 1, 1, 1, 0),
                dt(2026, 1, 2, 1, 0),
                dt(2026, 1, 3, 1, 0)
            ]
        );
    }

    #[test]
    fn weekday_rule_uses_local_date_not_utc_date() {
        // Sunday 23:59:59 local at UTC-5 is Monday 04:59:59 UTC; the next occurrence of
        // "every sunday" must be the following local Sunday, not the UTC-Sunday before it.
        let rule = parse("every sunday").unwrap();
        let from = dt(2026, 11, 9, 4, 59); // Sun Nov 8 23:59 local at UTC-5
        let next = advance_once(&rule, from, 300);
        assert_eq!(next, dt(2026, 11, 16, 4, 59));
        let occ = occurrences_between(&rule, from, from, dt(2026, 11, 30, 0, 0), 300);
        assert_eq!(occ[0], from);
        assert_eq!(occ[1], dt(2026, 11, 16, 4, 59));
    }

    #[test]
    fn canonical_normalizes_equivalent_spellings() {
        for (input, want) in [
            ("Daily", "every day"),
            ("every 1 days", "every day"),
            ("every 2 weeks", "every 2 weeks"),
            ("every sun", "every sunday"),
            ("every month on the 2nd", "every month on the 2nd"),
            ("every month on the 11", "every month on the 11th"),
            ("every day at 8am", "every day at 8am"),
            ("every friday at 5:00pm", "every friday at 5pm"),
            ("every day at noon", "every day at 12pm"),
            ("every day at midnight", "every day at 12am"),
        ] {
            assert_eq!(parse(input).unwrap().canonical(), want, "{input}");
        }
    }

    #[test]
    fn canonical_round_trips() {
        for c in [
            "every 3 months at 6:30pm",
            "every month on the 21st",
            "every 2 weeks",
            "every sunday at 12am",
        ] {
            assert_eq!(parse(c).unwrap().canonical(), c);
        }
    }

    #[test]
    fn twenty_four_hour_times_are_rejected() {
        // The time suffix accepts only am/pm, noon and midnight, so `canonical()` never
        // has to round-trip a 24-hour spelling.
        assert!(parse("every friday at 17:00").is_err());
    }

    #[test]
    fn zero_interval_is_rejected() {
        assert!(parse("every 0 days").is_err());
    }

    #[test]
    fn parse_monthly_weekday_spellings() {
        for (input, n, w) in [
            ("every month on the 2nd Sunday", 2, Weekday::Sun),
            ("monthly on the second sunday", 2, Weekday::Sun),
            ("every month on the third Friday", 3, Weekday::Fri),
            ("last friday of the month", -1, Weekday::Fri),
            ("the last fri of every month", -1, Weekday::Fri),
            ("every 1st monday of the month", 1, Weekday::Mon),
            ("first tuesday of each month at 7pm", 1, Weekday::Tue),
            ("every month on the 5th wednesday", 5, Weekday::Wed),
        ] {
            let unit = parse(input).unwrap().unit;
            assert!(
                matches!(unit, RecurrenceUnit::MonthlyWeekday(got_n, got_w) if got_n == n && got_w == w),
                "{input}: {unit:?}"
            );
        }
    }

    #[test]
    fn monthly_weekday_needs_a_monthly_marker_and_a_valid_ordinal() {
        assert!(parse("every 2nd monday").is_err());
        assert!(parse("6th friday of the month").is_err());
        assert!(parse("every month on the 2nd funday").is_err());
        // Plain day-of-month still parses as before.
        assert!(matches!(
            parse("every month on the 2nd").unwrap().unit,
            RecurrenceUnit::MonthlyDay(2)
        ));
    }

    #[test]
    fn canonical_monthly_weekday_round_trips() {
        for (input, want) in [
            (
                "Monthly on the Second Sunday",
                "every month on the 2nd sunday",
            ),
            ("last fri of the month", "every month on the last friday"),
            (
                "the third friday of every month at 6:30pm",
                "every month on the 3rd friday at 6:30pm",
            ),
        ] {
            let c = parse(input).unwrap().canonical();
            assert_eq!(c, want, "{input}");
            assert_eq!(parse(&c).unwrap().canonical(), c);
        }
    }

    #[test]
    fn occurrences_second_sunday() {
        let rule = parse("every month on the 2nd sunday").unwrap();
        let anchor = dt(2026, 1, 1, 9, 0);
        let result = occurrences_between(&rule, anchor, anchor, dt(2026, 4, 30, 0, 0), 0);
        assert_eq!(
            result,
            vec![
                dt(2026, 1, 11, 9, 0),
                dt(2026, 2, 8, 9, 0),
                dt(2026, 3, 8, 9, 0),
                dt(2026, 4, 12, 9, 0),
            ]
        );
    }

    #[test]
    fn occurrences_last_friday() {
        let rule = parse("last friday of the month").unwrap();
        let anchor = dt(2026, 1, 1, 9, 0);
        let result = occurrences_between(&rule, anchor, anchor, dt(2026, 3, 31, 0, 0), 0);
        assert_eq!(
            result,
            vec![
                dt(2026, 1, 30, 9, 0),
                dt(2026, 2, 27, 9, 0),
                dt(2026, 3, 27, 9, 0),
            ]
        );
    }

    #[test]
    fn advance_and_retreat_monthly_weekday() {
        let rule = parse("every month on the 5th friday").unwrap();
        // 2026: Jan has five Fridays (30th); Feb–Apr don't; May does (29th).
        let jan = dt(2026, 1, 30, 9, 0);
        let may = dt(2026, 5, 29, 9, 0);
        assert_eq!(advance_once(&rule, jan, 0), may);
        assert_eq!(retreat_once(&rule, may, 0), jan);

        // An off-pattern reference lands on the same month's occurrence.
        let rule = parse("every month on the 2nd sunday").unwrap();
        assert_eq!(
            advance_once(&rule, dt(2026, 1, 1, 9, 0), 0),
            dt(2026, 1, 11, 9, 0)
        );
        assert_eq!(
            advance_once(&rule, dt(2026, 1, 11, 9, 0), 0),
            dt(2026, 2, 8, 9, 0)
        );
        assert_eq!(
            retreat_once(&rule, dt(2026, 2, 8, 9, 0), 0),
            dt(2026, 1, 11, 9, 0)
        );
    }

    #[test]
    fn first_on_or_after_snaps_an_off_pattern_anchor() {
        let rule = parse("every month on the 2nd sunday").unwrap();
        assert_eq!(
            first_on_or_after(&rule, dt(2026, 1, 1, 9, 0), 0),
            dt(2026, 1, 11, 9, 0)
        );
        // On-pattern: unchanged.
        assert_eq!(
            first_on_or_after(&rule, dt(2026, 1, 11, 9, 0), 0),
            dt(2026, 1, 11, 9, 0)
        );
        // Past this month's: next month's.
        assert_eq!(
            first_on_or_after(&rule, dt(2026, 1, 12, 9, 0), 0),
            dt(2026, 2, 8, 9, 0)
        );
        // A time override keeps that same day's earlier slot.
        let rule = parse("every day at 8am").unwrap();
        assert_eq!(
            first_on_or_after(&rule, dt(2026, 1, 1, 21, 0), 0),
            dt(2026, 1, 1, 8, 0)
        );
        // Local-day evaluation: Sun Jan 11 07:00 UTC is Sat Jan 10 23:00 PST — a UTC 2nd
        // Sunday but not a local one — so it snaps to the local 2nd Sunday, 23:00 PST
        // (Mon Jan 12 07:00 UTC).
        let rule = parse("every month on the 2nd sunday").unwrap();
        let pst = 480;
        assert_eq!(
            first_on_or_after(&rule, dt(2026, 1, 11, 7, 0), pst),
            dt(2026, 1, 12, 7, 0)
        );
    }
}
