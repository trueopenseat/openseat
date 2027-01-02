use super::super::{DEFAULT_FIRINGS_PER_DAY, Schedule};
use super::*;

/// The tests of the whole schedule, whose tables are the cases here too.
const SCHEDULE_TESTS: &str = include_str!("../tests.rs");

/// Every text in quotes of those tests, whatever it is there for: the
/// fields of each table, and zones, dates and messages, which are refused
/// texts as well.
fn quoted() -> Vec<String> {
    let mut texts = Vec::new();
    for line in SCHEDULE_TESTS.lines() {
        let code = line.trim_start();
        if code.starts_with("//") {
            continue;
        }
        // No text of that file holds a quote or runs over a line.
        let pieces: Vec<&str> = code.split('"').collect();
        assert_eq!(pieces.len() % 2, 1, "{line}");
        for text in pieces.iter().skip(1).step_by(2) {
            texts.push(text.replace("\\t", "\t").replace("\\n", "\n"));
        }
    }
    texts
}

#[test]
fn the_fields_alone_say_what_the_whole_schedule_says() {
    let (mut accepted, mut refused) = (0, 0);
    let texts = quoted();
    // Of each table, a text with an escape or at its end: all were read.
    for text in [
        "30 * * * *",
        "0\t7  * *\t1",
        "0 0 29 2 *",
        "0 7 * * 1\n",
        "0000 7 * * *",
        "0 0 31 2,4,6,9,11 *",
        "* * 25 12 *",
    ] {
        assert!(texts.iter().any(|t| t == text), "{text:?} was not read");
    }
    for text in texts {
        match (Fields::parse(&text), Schedule::parse(&text, None)) {
            (Ok(fields), Ok(schedule)) => {
                accepted += 1;
                assert_eq!(fields.as_str(), schedule.fields(), "{text:?}");
                assert_eq!(fields.per_day(), schedule.per_day(), "{text:?}");
                assert_eq!(
                    fields.keeps_fixed_times(),
                    schedule.keeps_fixed_times(),
                    "{text:?}"
                );
                for limit in [0, 1, 24, DEFAULT_FIRINGS_PER_DAY, 1440] {
                    assert_eq!(fields.check(limit), schedule.check(limit), "{text:?}");
                }
            }
            (Err(fields), Err(schedule)) => {
                refused += 1;
                assert_eq!(fields, schedule, "{text:?}");
            }
            (fields, schedule) => panic!("{text:?}: {fields:?}, but {schedule:?}"),
        }
    }
    assert!(accepted > 100, "{accepted} accepted");
    assert!(refused > 100, "{refused} refused");
}

#[test]
fn the_fields_use_no_zone() {
    let source = include_str!("../fields.rs");
    assert!(source.contains("pub struct Fields"));
    // The rest of the schedule, by any path, brings the zone data and the
    // library into the module of the dashboard.
    for name in ["jiff", "croner", "super::", "crate::schedule"] {
        assert!(!source.contains(name), "`fields.rs` names `{name}`");
    }
}
