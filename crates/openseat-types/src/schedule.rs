//! Schedules of job-kind spaces: the grammar of the five fields, the time
//! zone, the firing times and the daily limit.
//!
//! The text is checked against the Hub's own grammar first; only a text
//! that passes is given to `croner`, which computes the firing times on
//! the local clock of the zone. Zone data is built into the binary
//! (`jiff` with `tzdb-bundle-always`), so every Hub of one release agrees.
//!
//! Across a clock change a schedule keeps fixed times when neither its
//! minute nor its hour field holds `*` or a step: a fixed time that a
//! zone skips fires once, at the first instant after the gap, and one it
//! repeats fires once, at the first occurrence. Any other schedule
//! follows real time: no firing for skipped times, a firing at both
//! occurrences of repeated ones. This is `croner`'s `NoWildcard` rule;
//! the Hub writes no clock-change code of its own.
//!
//! Times are milliseconds since the Unix epoch, as elsewhere in the Hub.

use crate::error::{Error, ErrorCode, Result};
use croner::Cron;
use croner::parser::{CronParser, FixedTimeRule, Seconds, Year};
use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};
use serde::{Deserialize, Serialize};
use std::fmt;

/// The zone of a schedule that names none.
pub const DEFAULT_ZONE: &str = "UTC";

/// The default of `limits.schedule_firings_per_day`: one every five
/// minutes.
pub const DEFAULT_FIRINGS_PER_DAY: u32 = 288;

/// How many local days ahead the daily limit is checked.
pub const LIMIT_DAYS: u32 = 366;

/// How many next firings a schedule shows.
pub const SHOWN_FIRINGS: usize = 5;

/// What happens to firings that were not started on time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Missed {
    /// None of them runs.
    #[default]
    Skip,
    /// The newest of them runs, once.
    RunOnce,
}

impl Missed {
    pub const fn as_str(self) -> &'static str {
        match self {
            Missed::Skip => "skip",
            Missed::RunOnce => "run_once",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "skip" => Some(Missed::Skip),
            "run_once" => Some(Missed::RunOnce),
            _ => None,
        }
    }
}

/// The firings due in an interval.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Due {
    /// How many there are.
    pub count: u64,
    /// The latest of them.
    pub newest: Option<i64>,
}

/// A checked schedule in its zone.
#[derive(Clone)]
pub struct Schedule {
    /// The five fields, separated by one space each.
    fields: String,
    zone: TimeZone,
    /// The zone's canonical name.
    zone_name: String,
    cron: Cron,
}

impl fmt::Debug for Schedule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Schedule({:?} in {})", self.fields, self.zone_name)
    }
}

impl PartialEq for Schedule {
    fn eq(&self, other: &Self) -> bool {
        self.fields == other.fields && self.zone_name == other.zone_name
    }
}

impl Eq for Schedule {}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::ScheduleInvalid, message)
}

/// The fields in order, with their names and ranges.
const FIELDS: [(&str, u32, u32); 5] = [
    ("minute", 0, 59),
    ("hour", 0, 23),
    ("day of month", 1, 31),
    ("month", 1, 12),
    ("day of week", 0, 7),
];

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

/// The number a value of field `index` stands for: digits, or a
/// three-letter name in the month and day-of-week fields.
fn value_of(index: usize, value: &str, whole: &str) -> Result<u32> {
    let (name, low, high) = FIELDS[index];
    if value.is_empty() {
        return Err(invalid(format!(
            "the {name} field `{whole}` has an empty value"
        )));
    }
    let number = if value.bytes().all(|b| b.is_ascii_digit()) {
        // More than three digits can only be out of range.
        if value.len() > 3 {
            u32::MAX
        } else {
            value.parse::<u32>().unwrap_or(u32::MAX)
        }
    } else {
        let names: &[&str] = match index {
            3 => &MONTHS,
            4 => &DAYS,
            _ => {
                return Err(invalid(format!(
                    "the {name} field `{whole}` holds `{value}`; only digits, `*`, `-`, `,` \
                     and `/` are allowed there"
                )));
            }
        };
        let lower = value.to_ascii_lowercase();
        let found = names.iter().position(|n| *n == lower).ok_or_else(|| {
            invalid(format!(
                "the {name} field `{whole}` holds `{value}`, which is neither a number nor a \
                 three-letter English name ({})",
                names.join(", ")
            ))
        })?;
        let found = u32::try_from(found).unwrap_or(0);
        if index == 3 { found + 1 } else { found }
    };
    if number < low || number > high {
        return Err(invalid(format!(
            "the {name} field `{whole}` holds `{value}`; it must be from {low} to {high}"
        )));
    }
    Ok(number)
}

/// Checks one field against the grammar: `*`, a value, a range `a-b`, a
/// list of those separated by commas, any of these with a step `/n`, the
/// step only on `*` or a range.
fn check_field(index: usize, field: &str) -> Result<()> {
    let (name, _, _) = FIELDS[index];
    for item in field.split(',') {
        if item.is_empty() {
            return Err(invalid(format!(
                "the {name} field `{field}` has an empty list entry"
            )));
        }
        let (base, step) = match item.split_once('/') {
            Some((base, step)) => (base, Some(step)),
            None => (item, None),
        };
        let is_range = base.contains('-');
        if base == "*" {
        } else if let Some((from, to)) = base.split_once('-') {
            if to.contains('-') {
                return Err(invalid(format!(
                    "the {name} field `{field}` has the range `{base}` with more than two ends"
                )));
            }
            let (a, mut b) = (value_of(index, from, field)?, value_of(index, to, field)?);
            // Sunday is 7 at the end of a range, as the library reads it,
            // so that `sat-sun` and `mon-sun` run forwards; `sun-sun` is
            // Sunday alone.
            if index == 4 && to.eq_ignore_ascii_case("sun") && !from.eq_ignore_ascii_case("sun") {
                b = 7;
            }
            if a > b {
                return Err(invalid(format!(
                    "the {name} field `{field}` has the range `{base}`, which runs backwards"
                )));
            }
        } else {
            value_of(index, base, field)?;
        }
        if let Some(step) = step {
            if base != "*" && !is_range {
                return Err(invalid(format!(
                    "the {name} field `{field}` has a step on the single value `{base}`; a step \
                     applies to `*` or to a range, such as `{base}-{}/{step}`",
                    FIELDS[index].2
                )));
            }
            let ok = !step.is_empty()
                && step.len() <= 3
                && step.bytes().all(|b| b.is_ascii_digit())
                && step.parse::<u32>().is_ok_and(|n| n >= 1);
            if !ok {
                return Err(invalid(format!(
                    "the {name} field `{field}` has the step `/{step}`; a step is a whole \
                     number from 1"
                )));
            }
        }
    }
    Ok(())
}

/// The five fields of a text that passes the grammar, separated by one
/// space each.
fn check_grammar(text: &str) -> Result<String> {
    let fields: Vec<&str> = text.split([' ', '\t']).filter(|f| !f.is_empty()).collect();
    if text.contains(['\n', '\r']) {
        return Err(invalid("a schedule is one line"));
    }
    if fields.len() != 5 {
        return Err(invalid(format!(
            "a schedule has five fields (minute, hour, day of month, month, day of week); \
             `{}` has {}",
            text.escape_default(),
            fields.len()
        )));
    }
    for (index, field) in fields.iter().enumerate() {
        let allowed = |c: char| {
            c.is_ascii_digit()
                || matches!(c, '*' | '-' | ',' | '/')
                || (index >= 3 && c.is_ascii_alphabetic())
        };
        if let Some(bad) = field.chars().find(|c| !allowed(*c)) {
            let (name, _, _) = FIELDS[index];
            return Err(invalid(format!(
                "the {name} field `{}` holds `{}`; only digits, `*`, `-`, `,` and `/` are \
                 allowed{}",
                field.escape_default(),
                bad.escape_default(),
                if index >= 3 {
                    ", and three-letter English names"
                } else {
                    ""
                }
            )));
        }
        check_field(index, field)?;
    }
    Ok(fields.join(" "))
}

/// The canonical name of a zone, or `schedule.invalid`.
pub fn canonical_zone(name: &str) -> Result<String> {
    zone(name).map(|(_, name)| name)
}

fn zone(name: &str) -> Result<(TimeZone, String)> {
    let unknown = || {
        invalid(format!(
            "`{}` is not a time zone this Hub knows; use an IANA name such as \
             `Europe/Warsaw` or `UTC`",
            name.escape_default()
        ))
    };
    if name.is_empty() || name.len() > 64 {
        return Err(unknown());
    }
    let zone = TimeZone::get(name).map_err(|_| unknown())?;
    let canonical = zone.iana_name().map(str::to_owned).ok_or_else(unknown)?;
    Ok((zone, canonical))
}

fn parser() -> CronParser {
    CronParser::builder()
        .seconds(Seconds::Disallowed)
        .year(Year::Disallowed)
        .fixed_time_rule(FixedTimeRule::NoWildcard)
        .build()
}

/// The instant `ms` in `zone`, to the second.
fn zoned(ms: i64, zone: &TimeZone) -> Option<ZonedDateTime> {
    let ts = Timestamp::from_second(ms.div_euclid(1000)).ok()?;
    Some(ts.to_zoned_datetime(zone.clone()))
}

fn millis(z: &ZonedDateTime) -> i64 {
    z.timestamp().as_millisecond()
}

impl Schedule {
    /// Checks `text` against the grammar and `zone` (UTC when `None`)
    /// against the zone data, and parses them.
    ///
    /// Errors: `schedule.invalid`.
    pub fn parse(text: &str, zone_name: Option<&str>) -> Result<Schedule> {
        let fields = check_grammar(text)?;
        let (zone, zone_name) = zone(zone_name.unwrap_or(DEFAULT_ZONE))?;
        let cron = parser()
            .parse(&fields)
            .map_err(|e| invalid(format!("`{fields}` is not a valid schedule: {e}")))?;
        Ok(Schedule {
            fields,
            zone,
            zone_name,
            cron,
        })
    }

    /// The five fields, separated by one space each.
    pub fn fields(&self) -> &str {
        &self.fields
    }

    /// The canonical name of the zone.
    pub fn zone_name(&self) -> &str {
        &self.zone_name
    }

    /// Whether the schedule keeps fixed times across a clock change:
    /// neither its minute nor its hour field holds `*` or a step.
    pub fn keeps_fixed_times(&self) -> bool {
        self.fields
            .split(' ')
            .take(2)
            .all(|f| !f.contains(['*', '/']))
    }

    /// The first firing after `after`, if there is one within the
    /// library's search limit.
    pub fn next_after(&self, after: i64) -> Option<i64> {
        let start = zoned(after, &self.zone)?;
        self.cron
            .find_next_occurrence(&start, false)
            .ok()
            .map(|z| millis(&z))
    }

    /// The firings after `after` and up to `up_to`, at most `cap`, in
    /// order. Each step starts from the exact instant of the previous
    /// firing, so a repeated hour is passed once.
    pub fn firings_between(&self, after: i64, up_to: i64, cap: usize) -> Vec<i64> {
        let mut out = Vec::new();
        let Some(mut current) = zoned(after, &self.zone) else {
            return out;
        };
        while out.len() < cap {
            let Ok(next) = self.cron.find_next_occurrence(&current, false) else {
                break;
            };
            let at = millis(&next);
            if at > up_to {
                break;
            }
            out.push(at);
            current = next;
        }
        out
    }

    /// The firings after `after` and up to `up_to`: how many, and the
    /// latest. Counts up to `count_cap`; beyond it the count is the cap
    /// and the latest is found by searching back from `up_to`.
    pub fn due(&self, after: i64, up_to: i64, count_cap: u64) -> Due {
        let mut due = Due::default();
        if up_to <= after {
            return due;
        }
        let Some(mut current) = zoned(after, &self.zone) else {
            return due;
        };
        loop {
            let Ok(next) = self.cron.find_next_occurrence(&current, false) else {
                return due;
            };
            let at = millis(&next);
            if at > up_to {
                return due;
            }
            due.count += 1;
            due.newest = Some(at);
            if due.count >= count_cap {
                break;
            }
            current = next;
        }
        // Too many to count: the latest is the last firing at or before
        // `up_to`.
        if let Some(end) = zoned(up_to, &self.zone)
            && let Ok(last) = self.cron.find_previous_occurrence(&end, true)
            && millis(&last) > after
        {
            due.newest = Some(millis(&last));
        }
        due
    }

    /// The most firings on one local day, over the `days` local days that
    /// begin with the day of `from`.
    pub fn max_per_day(&self, from: i64, days: u32) -> u32 {
        self.day_counts(from, days, u32::MAX).0
    }

    /// The highest count of firings on one local day, and that day; the
    /// count stops at the first day with more than `stop_above`.
    fn day_counts(&self, from: i64, days: u32, stop_above: u32) -> (u32, Option<String>) {
        let Some(start) = zoned(from, &self.zone) else {
            return (0, None);
        };
        let Ok(first_day) = start.start_of_day() else {
            return (0, None);
        };
        let Ok(end) = first_day
            .date()
            .checked_add(jiff::Span::new().days(i64::from(days)))
        else {
            return (0, None);
        };
        let Ok(next) = self.cron.find_next_occurrence(&first_day, true) else {
            return (0, None);
        };
        let mut current = next;
        let mut day = current.date();
        let mut count = 0u32;
        let mut best = (0u32, None);
        loop {
            if current.date() != day {
                day = current.date();
                count = 0;
            }
            if day >= end {
                break;
            }
            count += 1;
            if count > best.0 {
                best = (count, Some(day.to_string()));
                if count > stop_above {
                    break;
                }
            }
            match self.cron.find_next_occurrence(&current, false) {
                Ok(next) => current = next,
                Err(_) => break,
            }
        }
        best
    }

    /// Checks what a schedule must satisfy when it is set: that it fires
    /// at all, and at most `limit` times on every local day of the coming
    /// [`LIMIT_DAYS`].
    ///
    /// Errors: `schedule.invalid` for a schedule that never fires,
    /// `schedule.too_frequent` above the limit.
    pub fn check(&self, now: i64, limit: u32) -> Result<()> {
        if self.next_after(now).is_none() {
            return Err(invalid(format!(
                "`{}` never fires: no date matches its day and month fields",
                self.fields
            )));
        }
        let (most, day) = self.day_counts(now, LIMIT_DAYS, limit);
        if most > limit {
            return Err(Error::new(
                ErrorCode::ScheduleTooFrequent,
                format!(
                    "`{}` fires more than {limit} times on {} in {}; this server allows at most \
                     {limit} firings a day (`limits.schedule_firings_per_day`)",
                    self.fields,
                    day.unwrap_or_default(),
                    self.zone_name,
                ),
            )
            .with_detail(serde_json::json!({ "limit": limit })));
        }
        Ok(())
    }

    /// The instant in the schedule's zone, in RFC 3339 with its offset
    /// from UTC, to the second.
    pub fn local_text(&self, at: i64) -> String {
        local_text(at, &self.zone)
    }
}

fn local_text(at: i64, zone: &TimeZone) -> String {
    match zoned(at, zone) {
        Some(z) => z.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string(),
        None => at.to_string(),
    }
}

/// An instant in the named zone, as [`Schedule::local_text`] writes it,
/// or in UTC when the zone is not known.
pub fn local_text_in(at: i64, zone_name: &str) -> String {
    let zone = TimeZone::get(zone_name).unwrap_or(TimeZone::UTC);
    local_text(at, &zone)
}

/// The key that tells whether a schedule's firing times changed: the
/// fields and the zone, as written when they do not parse. `None`
/// without a schedule.
pub fn key(schedule: Option<&str>, zone_name: Option<&str>) -> Option<String> {
    let schedule = schedule?;
    let fields = check_grammar(schedule).unwrap_or_else(|_| schedule.to_owned());
    let zone_name = zone_name.unwrap_or(DEFAULT_ZONE);
    let zone_name = canonical_zone(zone_name).unwrap_or_else(|_| zone_name.to_owned());
    Some(format!("{fields} {zone_name}"))
}

#[cfg(test)]
mod tests;
