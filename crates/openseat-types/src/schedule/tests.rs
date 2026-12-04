use super::*;
use jiff::Timestamp;
use std::str::FromStr;

fn ms(text: &str) -> i64 {
    Timestamp::from_str(text).unwrap().as_millisecond()
}

fn schedule(fields: &str, zone: &str) -> Schedule {
    Schedule::parse(fields, Some(zone)).unwrap_or_else(|e| panic!("{fields}: {e}"))
}

/// A firing as the research printed it: local date, time and offset.
fn short(at: i64, zone: &str) -> String {
    let tz = TimeZone::get(zone).unwrap();
    Timestamp::from_millisecond(at)
        .unwrap()
        .to_zoned_datetime(tz)
        .strftime("%Y-%m-%d %H:%M%z")
        .to_string()
}

/// The next `n` firings after `start`, each found from the one before.
fn next_n(s: &Schedule, start: i64, n: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut at = start;
    for _ in 0..n {
        at = s.next_after(at).expect("a next firing");
        out.push(short(at, s.zone_name()));
    }
    out
}

fn refused(fields: &str, zone: Option<&str>) -> Error {
    match Schedule::parse(fields, zone) {
        Ok(s) => panic!("`{fields}` was accepted as {s:?}"),
        Err(e) => e,
    }
}

/// The cases of the research (`docs/research/libraries-stage-3a.md`,
/// "Cases run"): a schedule, its zone, the instant to start after, and
/// the six firings that follow, each found from the one before.
const CASES: &[(&str, &str, &str, &str, &[&str])] = &[
    // Daily 02:30, March.
    (
        "W1",
        "30 2 * * *",
        "Europe/Warsaw",
        "2026-03-27T12:00:00Z",
        &[
            "2026-03-28 02:30+0100",
            "2026-03-29 03:00+0200",
            "2026-03-30 02:30+0200",
            "2026-03-31 02:30+0200",
            "2026-04-01 02:30+0200",
            "2026-04-02 02:30+0200",
        ],
    ),
    // Daily 02:30, October.
    (
        "W2",
        "30 2 * * *",
        "Europe/Warsaw",
        "2026-10-23T12:00:00Z",
        &[
            "2026-10-24 02:30+0200",
            "2026-10-25 02:30+0200",
            "2026-10-26 02:30+0100",
            "2026-10-27 02:30+0100",
            "2026-10-28 02:30+0100",
            "2026-10-29 02:30+0100",
        ],
    ),
    // Hourly at :00, March.
    (
        "W3",
        "0 * * * *",
        "Europe/Warsaw",
        "2026-03-28T23:30:00Z",
        &[
            "2026-03-29 01:00+0100",
            "2026-03-29 03:00+0200",
            "2026-03-29 04:00+0200",
            "2026-03-29 05:00+0200",
            "2026-03-29 06:00+0200",
            "2026-03-29 07:00+0200",
        ],
    ),
    // Hourly at :00, October.
    (
        "W4",
        "0 * * * *",
        "Europe/Warsaw",
        "2026-10-24T22:30:00Z",
        &[
            "2026-10-25 01:00+0200",
            "2026-10-25 02:00+0200",
            "2026-10-25 02:00+0100",
            "2026-10-25 03:00+0100",
            "2026-10-25 04:00+0100",
            "2026-10-25 05:00+0100",
        ],
    ),
    // Hourly at :30, March.
    (
        "W5",
        "30 * * * *",
        "Europe/Warsaw",
        "2026-03-28T23:30:00Z",
        &[
            "2026-03-29 01:30+0100",
            "2026-03-29 03:30+0200",
            "2026-03-29 04:30+0200",
            "2026-03-29 05:30+0200",
            "2026-03-29 06:30+0200",
            "2026-03-29 07:30+0200",
        ],
    ),
    // Hourly at :30, October.
    (
        "W6",
        "30 * * * *",
        "Europe/Warsaw",
        "2026-10-24T22:45:00Z",
        &[
            "2026-10-25 01:30+0200",
            "2026-10-25 02:30+0200",
            "2026-10-25 02:30+0100",
            "2026-10-25 03:30+0100",
            "2026-10-25 04:30+0100",
            "2026-10-25 05:30+0100",
        ],
    ),
    // Hour a list, March.
    (
        "W7",
        "30 1,2 * * *",
        "Europe/Warsaw",
        "2026-03-28T12:00:00Z",
        &[
            "2026-03-29 01:30+0100",
            "2026-03-29 03:00+0200",
            "2026-03-30 01:30+0200",
            "2026-03-30 02:30+0200",
            "2026-03-31 01:30+0200",
            "2026-03-31 02:30+0200",
        ],
    ),
    // Hour a list, October.
    (
        "W8",
        "30 1,2 * * *",
        "Europe/Warsaw",
        "2026-10-24T12:00:00Z",
        &[
            "2026-10-25 01:30+0200",
            "2026-10-25 02:30+0200",
            "2026-10-26 01:30+0100",
            "2026-10-26 02:30+0100",
            "2026-10-27 01:30+0100",
            "2026-10-27 02:30+0100",
        ],
    ),
    // Hour a number, minute a step, March.
    (
        "W9",
        "*/20 2 * * *",
        "Europe/Warsaw",
        "2026-03-28T12:00:00Z",
        &[
            "2026-03-30 02:00+0200",
            "2026-03-30 02:20+0200",
            "2026-03-30 02:40+0200",
            "2026-03-31 02:00+0200",
            "2026-03-31 02:20+0200",
            "2026-03-31 02:40+0200",
        ],
    ),
    // Hour a number, minute a step, October.
    (
        "W10",
        "*/20 2 * * *",
        "Europe/Warsaw",
        "2026-10-24T12:00:00Z",
        &[
            "2026-10-25 02:00+0200",
            "2026-10-25 02:20+0200",
            "2026-10-25 02:40+0200",
            "2026-10-25 02:00+0100",
            "2026-10-25 02:20+0100",
            "2026-10-25 02:40+0100",
        ],
    ),
    // Hour a range, March.
    (
        "W11",
        "30 1-3 * * *",
        "Europe/Warsaw",
        "2026-03-28T12:00:00Z",
        &[
            "2026-03-29 01:30+0100",
            "2026-03-29 03:00+0200",
            "2026-03-29 03:30+0200",
            "2026-03-30 01:30+0200",
            "2026-03-30 02:30+0200",
            "2026-03-30 03:30+0200",
        ],
    ),
    // Hour */2, October.
    (
        "W12",
        "30 */2 * * *",
        "Europe/Warsaw",
        "2026-10-24T20:00:00Z",
        &[
            "2026-10-24 22:30+0200",
            "2026-10-25 00:30+0200",
            "2026-10-25 02:30+0200",
            "2026-10-25 02:30+0100",
            "2026-10-25 04:30+0100",
            "2026-10-25 06:30+0100",
        ],
    ),
    // Daily 01:45, April (repeated).
    (
        "L1",
        "45 1 * * *",
        "Australia/Lord_Howe",
        "2026-04-03T12:00:00Z",
        &[
            "2026-04-04 01:45+1100",
            "2026-04-05 01:45+1100",
            "2026-04-06 01:45+1030",
            "2026-04-07 01:45+1030",
            "2026-04-08 01:45+1030",
            "2026-04-09 01:45+1030",
        ],
    ),
    // Daily 02:15, October (skipped).
    (
        "L2",
        "15 2 * * *",
        "Australia/Lord_Howe",
        "2026-10-02T12:00:00Z",
        &[
            "2026-10-03 02:15+1030",
            "2026-10-04 02:30+1100",
            "2026-10-05 02:15+1100",
            "2026-10-06 02:15+1100",
            "2026-10-07 02:15+1100",
            "2026-10-08 02:15+1100",
        ],
    ),
    // Every 15 minutes, April.
    (
        "L3",
        "*/15 * * * *",
        "Australia/Lord_Howe",
        "2026-04-04T14:10:00Z",
        &[
            "2026-04-05 01:15+1100",
            "2026-04-05 01:30+1100",
            "2026-04-05 01:45+1100",
            "2026-04-05 01:30+1030",
            "2026-04-05 01:45+1030",
            "2026-04-05 02:00+1030",
        ],
    ),
    // Every 15 minutes, October.
    (
        "L4",
        "*/15 * * * *",
        "Australia/Lord_Howe",
        "2026-10-03T15:10:00Z",
        &[
            "2026-10-04 01:45+1030",
            "2026-10-04 02:30+1100",
            "2026-10-04 02:45+1100",
            "2026-10-04 03:00+1100",
            "2026-10-04 03:15+1100",
            "2026-10-04 03:30+1100",
        ],
    ),
    // Daily 12:00 across the missing day.
    (
        "A1",
        "0 12 * * *",
        "Pacific/Apia",
        "2011-12-27T12:00:00Z",
        &[
            "2011-12-27 12:00-1000",
            "2011-12-28 12:00-1000",
            "2011-12-29 12:00-1000",
            "2011-12-31 00:00+1400",
            "2011-12-31 12:00+1400",
            "2012-01-01 12:00+1400",
        ],
    ),
    // On the 30th only.
    (
        "A2",
        "0 12 30 * *",
        "Pacific/Apia",
        "2011-11-01T00:00:00Z",
        &[
            "2011-11-30 12:00-1000",
            "2012-01-30 12:00+1400",
            "2012-03-30 12:00+1400",
            "2012-04-30 12:00+1300",
            "2012-05-30 12:00+1300",
            "2012-06-30 12:00+1300",
        ],
    ),
    // Fridays (30 Dec 2011 was a Friday).
    (
        "A3",
        "0 9 * * 5",
        "Pacific/Apia",
        "2011-12-20T00:00:00Z",
        &[
            "2011-12-23 09:00-1000",
            "2012-01-06 09:00+1400",
            "2012-01-13 09:00+1400",
            "2012-01-20 09:00+1400",
            "2012-01-27 09:00+1400",
            "2012-02-03 09:00+1400",
        ],
    ),
    // Hourly across the missing day.
    (
        "A4",
        "0 * * * *",
        "Pacific/Apia",
        "2011-12-30T07:30:00Z",
        &[
            "2011-12-29 22:00-1000",
            "2011-12-29 23:00-1000",
            "2011-12-31 00:00+1400",
            "2011-12-31 01:00+1400",
            "2011-12-31 02:00+1400",
            "2011-12-31 03:00+1400",
        ],
    ),
    // 13th or Friday.
    (
        "D1",
        "0 7 13 * 5",
        "UTC",
        "2026-11-01T00:00:00Z",
        &[
            "2026-11-06 07:00+0000",
            "2026-11-13 07:00+0000",
            "2026-11-20 07:00+0000",
            "2026-11-27 07:00+0000",
            "2026-12-04 07:00+0000",
            "2026-12-11 07:00+0000",
        ],
    ),
    // Day of month */2 with Monday.
    (
        "D2",
        "0 7 */2 * 1",
        "UTC",
        "2026-11-01T00:00:00Z",
        &[
            "2026-11-01 07:00+0000",
            "2026-11-02 07:00+0000",
            "2026-11-03 07:00+0000",
            "2026-11-05 07:00+0000",
            "2026-11-07 07:00+0000",
            "2026-11-09 07:00+0000",
        ],
    ),
    // 1-7 with Monday.
    (
        "D3",
        "0 7 1-7 * 1",
        "UTC",
        "2026-11-01T00:00:00Z",
        &[
            "2026-11-01 07:00+0000",
            "2026-11-02 07:00+0000",
            "2026-11-03 07:00+0000",
            "2026-11-04 07:00+0000",
            "2026-11-05 07:00+0000",
            "2026-11-06 07:00+0000",
        ],
    ),
    // Daily 02:30, resume after the first 02:30 (00:45Z).
    (
        "R1",
        "30 2 * * *",
        "Europe/Warsaw",
        "2026-10-25T00:45:00Z",
        &[
            "2026-10-26 02:30+0100",
            "2026-10-27 02:30+0100",
            "2026-10-28 02:30+0100",
            "2026-10-29 02:30+0100",
            "2026-10-30 02:30+0100",
            "2026-10-31 02:30+0100",
        ],
    ),
    // Daily 02:30, resume inside the second pass (01:15Z).
    (
        "R2",
        "30 2 * * *",
        "Europe/Warsaw",
        "2026-10-25T01:15:00Z",
        &[
            "2026-10-26 02:30+0100",
            "2026-10-27 02:30+0100",
            "2026-10-28 02:30+0100",
            "2026-10-29 02:30+0100",
            "2026-10-30 02:30+0100",
            "2026-10-31 02:30+0100",
        ],
    ),
    // Hourly :30, resume inside the second pass (01:15Z).
    (
        "R3",
        "30 * * * *",
        "Europe/Warsaw",
        "2026-10-25T01:15:00Z",
        &[
            "2026-10-25 02:30+0100",
            "2026-10-25 03:30+0100",
            "2026-10-25 04:30+0100",
            "2026-10-25 05:30+0100",
            "2026-10-25 06:30+0100",
            "2026-10-25 07:30+0100",
        ],
    ),
];

#[test]
fn the_cases_of_the_research_give_the_firings_it_recorded() {
    for (id, fields, zone, start, expected) in CASES {
        let s = schedule(fields, zone);
        let got = next_n(&s, ms(start), expected.len());
        assert_eq!(&got, expected, "case {id}: `{fields}` in {zone}");
        // Iterating gives the same firings as asking one at a time.
        let end = s
            .firings_between(ms(start), i64::MAX, expected.len())
            .into_iter()
            .map(|at| short(at, zone))
            .collect::<Vec<_>>();
        assert_eq!(&end, expected, "case {id} by iteration");
    }
}

/// The firings of a schedule on one local date, in its zone.
fn on_day(s: &Schedule, day: &str) -> Vec<String> {
    let tz = TimeZone::get(s.zone_name()).unwrap();
    let date = jiff::civil::Date::from_str(day).unwrap();
    let from = date.to_zoned_datetime(tz.clone()).unwrap();
    let to = date.tomorrow().unwrap().to_zoned_datetime(tz).unwrap();
    s.firings_between(
        from.timestamp().as_millisecond() - 1,
        to.timestamp().as_millisecond() - 1,
        1000,
    )
    .into_iter()
    .map(|at| short(at, s.zone_name()))
    .collect()
}

#[test]
fn a_fixed_time_fires_once_on_both_days_of_a_clock_change() {
    let s = schedule("30 2 * * *", "Europe/Warsaw");
    assert!(s.keeps_fixed_times());
    // Forward over 02:30: once, at the first instant after the gap.
    assert_eq!(on_day(&s, "2026-03-29"), ["2026-03-29 03:00+0200"]);
    // Back over 02:30: once, at the first occurrence.
    assert_eq!(on_day(&s, "2026-10-25"), ["2026-10-25 02:30+0200"]);
    // Lord Howe moves by half an hour.
    let s = schedule("15 2 * * *", "Australia/Lord_Howe");
    assert_eq!(on_day(&s, "2026-10-04"), ["2026-10-04 02:30+1100"]);
    let s = schedule("45 1 * * *", "Australia/Lord_Howe");
    assert_eq!(on_day(&s, "2026-04-05"), ["2026-04-05 01:45+1100"]);
}

/// The firings in each real hour (of UTC) of a local day.
fn per_real_hour(s: &Schedule, day: &str) -> Vec<usize> {
    let tz = TimeZone::get(s.zone_name()).unwrap();
    let date = jiff::civil::Date::from_str(day).unwrap();
    let from = date
        .to_zoned_datetime(tz.clone())
        .unwrap()
        .timestamp()
        .as_millisecond();
    let to = date
        .tomorrow()
        .unwrap()
        .to_zoned_datetime(tz)
        .unwrap()
        .timestamp()
        .as_millisecond();
    let mut counts = Vec::new();
    let mut hour = from;
    while hour < to {
        counts.push(s.firings_between(hour - 1, hour + 3_600_000 - 1, 100).len());
        hour += 3_600_000;
    }
    counts
}

#[test]
fn a_schedule_with_star_hours_follows_real_time_through_both_changes() {
    let s = schedule("*/15 * * * *", "Europe/Warsaw");
    assert!(!s.keeps_fixed_times());
    // The forward day has 23 real hours, the back day 25: four firings
    // in each.
    assert_eq!(per_real_hour(&s, "2026-03-29"), vec![4; 23]);
    assert_eq!(per_real_hour(&s, "2026-10-25"), vec![4; 25]);
    // Hourly: no firing for the skipped hour, both occurrences of the
    // repeated one.
    let hourly = schedule("0 * * * *", "Europe/Warsaw");
    assert_eq!(on_day(&hourly, "2026-03-29").len(), 23);
    assert_eq!(on_day(&hourly, "2026-10-25").len(), 25);
    let both: Vec<String> = on_day(&hourly, "2026-10-25")
        .into_iter()
        .filter(|f| f.contains(" 02:00"))
        .collect();
    assert_eq!(both, ["2026-10-25 02:00+0200", "2026-10-25 02:00+0100"]);
    assert!(
        !on_day(&hourly, "2026-03-29")
            .iter()
            .any(|f| f.contains(" 02:"))
    );
}

#[test]
fn the_fixed_time_rule_looks_at_the_minute_and_the_hour_together() {
    // A step in the minute field makes the schedule follow real time even
    // with a single hour (S3A-18): no firing in the skipped hour, both
    // passes of the repeated one.
    let s = schedule("*/20 2 * * *", "Europe/Warsaw");
    assert!(!s.keeps_fixed_times());
    assert!(on_day(&s, "2026-03-29").is_empty());
    assert_eq!(on_day(&s, "2026-10-25").len(), 6);
    // Ranges and lists keep fixed times.
    for fields in ["30 1,2 * * *", "30 1-3 * * *", "0,30 7 * * *"] {
        assert!(schedule(fields, "UTC").keeps_fixed_times(), "{fields}");
    }
    for fields in ["* 7 * * *", "0 * * * *", "0 */2 * * *", "1-10/3 7 * * *"] {
        assert!(!schedule(fields, "UTC").keeps_fixed_times(), "{fields}");
    }
}

#[test]
fn resuming_inside_a_repeated_hour_does_not_fire_again() {
    let s = schedule("30 2 * * *", "Europe/Warsaw");
    // From the instant of the first 02:30, as from a mark.
    let first = ms("2026-10-25T00:30:00Z");
    assert_eq!(short(first, "Europe/Warsaw"), "2026-10-25 02:30+0200");
    assert_eq!(
        short(s.next_after(first).unwrap(), "Europe/Warsaw"),
        "2026-10-26 02:30+0100"
    );
    // From an instant inside the second pass of the hour.
    for start in [
        "2026-10-25T01:00:00Z",
        "2026-10-25T01:15:00Z",
        "2026-10-25T01:45:00Z",
    ] {
        assert_eq!(
            short(s.next_after(ms(start)).unwrap(), "Europe/Warsaw"),
            "2026-10-26 02:30+0100",
            "{start}"
        );
    }
    assert_eq!(s.due(first, ms("2026-10-25T23:00:00Z"), 100).count, 0);
}

#[test]
fn a_whole_skipped_day_moves_a_fixed_time_to_the_first_instant_after_it() {
    // Pacific/Apia skipped 30 December 2011 (S3A-20).
    let s = schedule("0 12 * * *", "Pacific/Apia");
    assert!(on_day(&s, "2011-12-30").is_empty());
    assert_eq!(
        on_day(&s, "2011-12-31"),
        ["2011-12-31 00:00+1400", "2011-12-31 12:00+1400"]
    );
}

#[test]
fn either_day_field_matches_when_both_are_restricted() {
    // `0 0 13 * 5`: the 13th and every Friday.
    let s = schedule("0 0 13 * 5", "UTC");
    let got: Vec<String> = s
        .firings_between(ms("2026-11-01T00:00:00Z"), ms("2026-12-01T00:00:00Z"), 100)
        .into_iter()
        .map(|at| short(at, "UTC"))
        .collect();
    assert_eq!(
        got,
        [
            "2026-11-06 00:00+0000",
            "2026-11-13 00:00+0000",
            "2026-11-20 00:00+0000",
            "2026-11-27 00:00+0000",
        ]
    );
    let s = schedule("0 0 13 * 1", "UTC");
    let got = s.firings_between(ms("2026-11-01T00:00:00Z"), ms("2026-12-01T00:00:00Z"), 100);
    // Five Mondays in November 2026 (2, 9, 16, 23, 30) and Friday the 13th.
    assert_eq!(got.len(), 6);
    // A day field is restricted unless it is exactly `*`: `*/2` with
    // Monday fires on odd days and on Mondays (S3A-20).
    let s = schedule("0 7 */2 * 1", "UTC");
    let days: Vec<String> = s
        .firings_between(ms("2026-11-01T00:00:00Z"), ms("2026-11-10T00:00:00Z"), 100)
        .into_iter()
        .map(|at| short(at, "UTC")[8..10].to_owned())
        .collect();
    assert_eq!(days, ["01", "02", "03", "05", "07", "09"]);
}

#[test]
fn names_and_numbers_of_days_and_months_mean_the_same() {
    let start = ms("2026-11-01T00:00:00Z");
    let monday = schedule("0 7 * * 1", "UTC");
    for same in ["0 7 * * MON", "0 7 * * mon", "0 7 * * Mon"] {
        assert_eq!(
            schedule(same, "UTC").firings_between(start, start + 30 * 86_400_000, 100),
            monday.firings_between(start, start + 30 * 86_400_000, 100),
            "{same}"
        );
    }
    let sunday = schedule("0 7 * * 0", "UTC");
    for same in ["0 7 * * 7", "0 7 * * SUN", "0 7 * * sun"] {
        assert_eq!(
            schedule(same, "UTC").firings_between(start, start + 30 * 86_400_000, 100),
            sunday.firings_between(start, start + 30 * 86_400_000, 100),
            "{same}"
        );
    }
    assert_eq!(
        short(sunday.next_after(start).unwrap(), "UTC"),
        "2026-11-01 07:00+0000"
    );
    let weekdays = schedule("0 7 * * 1-5", "UTC");
    for same in ["0 7 * * MON-FRI", "0 7 * * mon-Fri", "0 7 * * 1,2,3,4,5"] {
        assert_eq!(
            schedule(same, "UTC").firings_between(start, start + 30 * 86_400_000, 100),
            weekdays.firings_between(start, start + 30 * 86_400_000, 100),
            "{same}"
        );
    }
    // Sunday ends a range as 7, as the library reads it.
    let all_days = schedule("0 7 * * *", "UTC");
    for (fields, same) in [
        ("0 7 * * sat-sun", "0 7 * * 0,6"),
        ("0 7 * * SAT-SUN", "0 7 * * 6-7"),
        ("0 7 * * fri-sun", "0 7 * * 5-7"),
        ("0 7 * * mon-sun", "0 7 * * 1-7"),
        ("0 7 * * sun-sat", "0 7 * * 0-6"),
        ("0 7 * * sun-sun", "0 7 * * 0"),
    ] {
        assert_eq!(
            schedule(fields, "UTC").firings_between(start, start + 30 * 86_400_000, 100),
            schedule(same, "UTC").firings_between(start, start + 30 * 86_400_000, 100),
            "{fields}"
        );
    }
    assert_eq!(
        schedule("0 7 * * mon-sun", "UTC").firings_between(start, start + 30 * 86_400_000, 100),
        all_days.firings_between(start, start + 30 * 86_400_000, 100),
    );
    let months = schedule("0 7 1 jan,Jul *", "UTC");
    assert_eq!(
        months
            .firings_between(start, start + 366 * 86_400_000, 100)
            .len(),
        2
    );
}

#[test]
fn the_grammar_accepts_the_forms_of_the_specification() {
    for fields in [
        "0 7 * * 1-5",
        "*/5 * * * *",
        "*/7 * * * *",
        "1-10/3 * * * *",
        "0 7 1,15 * *",
        "0 7 * * 7",
        "0 7 * * 5-7",
        "0 7 * * 0-7",
        "0\t7  * *\t1",
        "  0 7 * * 1  ",
        "0-59/15 0-23/2 1-31 1-12 0-6",
        "0 0 29 2 *",
    ] {
        Schedule::parse(fields, None).unwrap_or_else(|e| panic!("{fields}: {e}"));
    }
    assert_eq!(schedule("0\t7  * *\t1", "UTC").fields(), "0 7 * * 1");
}

#[test]
fn the_grammar_refuses_what_the_specification_excludes() {
    for fields in [
        "",
        "0 7 * *",
        "0 0 7 * * *",
        "0 7 * * * 2027",
        "@daily",
        "@hourly",
        "0 7 ? * *",
        "0 7 L * *",
        "0 7 15W * *",
        "0 7 * * 5#2",
        "0 7 * * +MON",
        "0 7 * * monday",
        "0 7 * * MO",
        "0 7 * jan *x",
        "0 jan * * *",
        "0 7 * * jan",
        "0 7 * mon *",
        "H 7 * * *",
        "60 7 * * *",
        "0 24 * * *",
        "0 7 0 * *",
        "0 7 32 * *",
        "0 7 * 0 *",
        "0 7 * 13 *",
        "0 7 * * 8",
        "*/0 * * * *",
        "5-1 * * * *",
        "5/15 * * * *",
        "0 7/2 * * *",
        "1-2-3 * * * *",
        "0,,5 * * * *",
        "0, * * * *",
        "-1 * * * *",
        "*/ * * * *",
        "0 7 * * 1\n",
        "0 7 * * ½",
        "0000 7 * * *",
    ] {
        let e = refused(fields, None);
        assert_eq!(e.code, ErrorCode::ScheduleInvalid, "{fields:?}: {e}");
    }
}

#[test]
fn a_zone_is_an_iana_name_and_is_stored_canonical() {
    assert_eq!(
        schedule("0 7 * * *", "europe/warsaw").zone_name(),
        "Europe/Warsaw"
    );
    assert_eq!(
        Schedule::parse("0 7 * * *", None).unwrap().zone_name(),
        "UTC"
    );
    for zone in [
        "Mars/Olympus",
        "",
        "+01:00",
        "CET+1",
        "../../etc/passwd",
        "Europe/",
    ] {
        let e = refused("0 7 * * *", Some(zone));
        assert_eq!(e.code, ErrorCode::ScheduleInvalid, "{zone}");
    }
    assert_eq!(
        canonical_zone("australia/lord_howe").unwrap(),
        "Australia/Lord_Howe"
    );
}

#[test]
fn the_zone_data_is_the_bundled_one() {
    // Cuba does not fall back in 2026 by tzdata 2026f; older data says
    // -05:00. The result does not depend on the machine's zoneinfo.
    assert_eq!(
        local_text_in(ms("2026-11-02T17:00:00Z"), "America/Havana"),
        "2026-11-02T13:00:00-04:00"
    );
}

#[test]
fn a_schedule_that_never_fires_is_invalid() {
    let now = ms("2026-12-04T00:00:00Z");
    for fields in [
        "0 0 30 2 *",
        "0 0 31 2 *",
        "0 0 31 4 *",
        "0 0 31 2,4,6,9,11 *",
    ] {
        let s = schedule(fields, "UTC");
        assert_eq!(s.next_after(now), None, "{fields}");
        let e = s.check(DEFAULT_FIRINGS_PER_DAY).unwrap_err();
        assert_eq!(e.code, ErrorCode::ScheduleInvalid, "{fields}");
        assert!(e.message.contains("never fires"), "{fields}: {e}");
    }
    // 29 February comes round; a restricted day of the week matches
    // whatever the day of the month.
    for fields in ["0 0 29 2 *", "0 0 30 2 1", "0 0 31 1-4 *", "0 0 */30 2 *"] {
        let s = schedule(fields, "UTC");
        assert!(s.next_after(now).is_some(), "{fields}");
        s.check(DEFAULT_FIRINGS_PER_DAY)
            .unwrap_or_else(|e| panic!("{fields}: {e}"));
    }
    assert_eq!(
        short(
            schedule("0 0 29 2 *", "UTC").next_after(now).unwrap(),
            "UTC"
        ),
        "2028-02-29 00:00+0000"
    );
}

#[test]
fn the_daily_limit_counts_minutes_times_hours() {
    for (fields, per_day) in [
        ("* * * * *", 1440),
        ("*/5 * * * *", 288),
        ("*/7 * * * *", 216),
        ("*/4 * * * *", 360),
        ("0 * * * *", 24),
        ("0 */2 * * *", 12),
        ("0,30 9-17 * * 1-5", 18),
        ("1-10/3 0-23/2 * * *", 48),
        ("0 7 * * *", 1),
        ("* * 25 12 *", 1440),
    ] {
        assert_eq!(schedule(fields, "UTC").per_day(), per_day, "{fields}");
    }
    let e = schedule("* * * * *", "UTC")
        .check(DEFAULT_FIRINGS_PER_DAY)
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::ScheduleTooFrequent);
    assert_eq!(e.code.http_status(), Some(400));
    // Every five minutes is the default limit exactly, in every zone,
    // also those whose clocks change, by an hour or by half an hour; every
    // seven is under it, every four over it.
    for zone in [
        "UTC",
        "Europe/Warsaw",
        "Australia/Lord_Howe",
        "America/Havana",
    ] {
        let every_five = schedule("*/5 * * * *", zone);
        assert_eq!(every_five.per_day(), 288, "{zone}");
        every_five
            .check(DEFAULT_FIRINGS_PER_DAY)
            .unwrap_or_else(|e| panic!("{zone}: {e}"));
        schedule("*/7 * * * *", zone)
            .check(DEFAULT_FIRINGS_PER_DAY)
            .unwrap();
        let e = schedule("*/4 * * * *", zone)
            .check(DEFAULT_FIRINGS_PER_DAY)
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::ScheduleTooFrequent, "{zone}");
    }
    // A lower limit of the operator.
    let e = schedule("0 * * * *", "UTC").check(12).unwrap_err();
    assert_eq!(e.code, ErrorCode::ScheduleTooFrequent);
    schedule("0 */2 * * *", "UTC").check(12).unwrap();
    // The day clocks go back on has 25 hourly firings in fact; the limit
    // counts a day without a change.
    let hourly = schedule("0 * * * *", "Europe/Warsaw");
    assert_eq!(
        on_day(&hourly, "2026-10-25").len(),
        25,
        "the long day is as it was"
    );
    hourly.check(24).unwrap();
    // Only one day in the year that fires often is enough to refuse.
    assert_eq!(
        schedule("* * 25 12 *", "UTC")
            .check(DEFAULT_FIRINGS_PER_DAY)
            .unwrap_err()
            .code,
        ErrorCode::ScheduleTooFrequent
    );
}

#[test]
fn due_firings_are_counted_and_the_newest_found() {
    let s = schedule("0 7 * * *", "Europe/Warsaw");
    let mark = ms("2026-12-01T06:00:00Z");
    // Three firings after the mark: the 2nd, 3rd and 4th at 07:00 local
    // (06:00Z).
    let due = s.due(mark, ms("2026-12-04T06:30:00Z"), 1000);
    assert_eq!(due.count, 3);
    assert_eq!(due.newest, Some(ms("2026-12-04T06:00:00Z")));
    // A firing exactly at the end is due; one exactly at the mark is not.
    let due = s.due(ms("2026-12-02T06:00:00Z"), ms("2026-12-03T06:00:00Z"), 1000);
    assert_eq!(due.count, 1);
    assert_eq!(due.newest, Some(ms("2026-12-03T06:00:00Z")));
    assert_eq!(s.due(mark, mark, 1000), Due::default());
    assert_eq!(s.due(mark, mark - 1, 1000), Due::default());
    // Beyond the cap the count stops and the newest is still the newest.
    let every_minute = schedule("* * * * *", "UTC");
    let due = every_minute.due(ms("2026-12-01T00:00:00Z"), ms("2026-12-04T00:00:30Z"), 100);
    assert_eq!(due.count, 100);
    assert_eq!(due.newest, Some(ms("2026-12-04T00:00:00Z")));
}

#[test]
fn the_next_firings_are_shown_with_their_offset() {
    let s = schedule("0 7 * * 1-5", "Europe/Warsaw");
    let next = s.firings_between(ms("2026-11-30T12:00:00Z"), i64::MAX, SHOWN_FIRINGS);
    let text: Vec<String> = next.iter().map(|at| s.local_text(*at)).collect();
    assert_eq!(
        text,
        [
            "2026-12-01T07:00:00+01:00",
            "2026-12-02T07:00:00+01:00",
            "2026-12-03T07:00:00+01:00",
            "2026-12-04T07:00:00+01:00",
            "2026-12-07T07:00:00+01:00",
        ]
    );
}

#[test]
fn the_key_changes_with_the_fields_and_the_zone_only() {
    assert_eq!(key(None, Some("UTC")), None);
    assert_eq!(
        key(Some("0 7 * * 1"), Some("europe/warsaw")),
        key(Some("0  7 * * 1"), Some("Europe/Warsaw"))
    );
    assert_eq!(
        key(Some("0 7 * * 1"), None),
        key(Some("0 7 * * 1"), Some("UTC"))
    );
    assert_ne!(key(Some("0 7 * * 1"), None), key(Some("0 8 * * 1"), None));
    assert_ne!(
        key(Some("0 7 * * 1"), None),
        key(Some("0 7 * * 1"), Some("Europe/Warsaw"))
    );
}

#[test]
fn missed_is_skip_or_run_once() {
    assert_eq!(Missed::default(), Missed::Skip);
    for m in [Missed::Skip, Missed::RunOnce] {
        assert_eq!(Missed::parse(m.as_str()), Some(m));
        assert_eq!(
            serde_json::to_value(m).unwrap(),
            serde_json::Value::from(m.as_str())
        );
    }
    assert_eq!(Missed::parse("always"), None);
}
