//! The five fields of a schedule: the grammar, the daily count and the
//! limit. Everything here follows from the text alone, without zone data
//! and without a library, so the dashboard checks a schedule in the
//! browser with the same code and the same words as the Hub.

use crate::error::{Error, ErrorCode, Result};

pub(super) fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::ScheduleInvalid, message)
}

/// Five fields that passed the grammar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fields {
    /// The fields as they were given, separated by one space each.
    text: String,
    shape: Shape,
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
/// step only on `*` or a range. Returns the values it matches, one bit
/// each; in the day-of-week field 7 is Sunday's bit 0.
fn check_field(index: usize, field: &str) -> Result<u64> {
    let (name, low, high) = FIELDS[index];
    let mut set = 0u64;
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
        let (from_value, to_value);
        if base == "*" {
            (from_value, to_value) = (low, high);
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
            (from_value, to_value) = (a, b);
        } else {
            let value = value_of(index, base, field)?;
            (from_value, to_value) = (value, value);
        }
        let mut every = 1;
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
            every = step.parse::<u32>().unwrap_or(1);
        }
        let mut value = from_value;
        while value <= to_value {
            set |= 1 << value;
            value += every;
        }
    }
    if index == 4 && set & (1 << 7) != 0 {
        set = (set & !(1 << 7)) | 1;
    }
    Ok(set)
}

/// What the fields allow, worked out from the values they match without
/// asking the library: how often a schedule fires on a day it fires, and
/// whether any day matches at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shape {
    /// Matching minutes times matching hours: the firings on a day the
    /// day fields match and the clock does not change.
    per_day: u32,
    /// Whether some date matches the day and month fields.
    fires: bool,
}

/// The longest each month can be, February in a leap year.
const MONTH_DAYS: [u32; 12] = [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];

fn shape(fields: &[&str], sets: [u64; 5]) -> Shape {
    let per_day = sets[0].count_ones() * sets[1].count_ones();
    // A day field is restricted unless it is exactly `*`; when the day of
    // the week is, a firing happens on a matching weekday, and every week
    // has each, so the schedule fires. Otherwise some day of a matching
    // month must exist.
    let fires = fields[4] != "*"
        || (1..=12u32).any(|month| {
            sets[3] & (1 << month) != 0
                && (1..=MONTH_DAYS[(month - 1) as usize]).any(|day| sets[2] & (1 << day) != 0)
        });
    Shape { per_day, fires }
}

impl Fields {
    /// Checks `text` against the grammar. That some date matches, and the
    /// daily limit, are for [`Fields::check`].
    ///
    /// Errors: `schedule.invalid`.
    pub fn parse(text: &str) -> Result<Self> {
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
        let mut sets = [0u64; 5];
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
            sets[index] = check_field(index, field)?;
        }
        Ok(Self {
            text: fields.join(" "),
            shape: shape(&fields, sets),
        })
    }

    /// The five fields, separated by one space each.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Matching minutes times matching hours: the firings on a day the day
    /// fields match and the clock does not change.
    pub fn per_day(&self) -> u32 {
        self.shape.per_day
    }

    /// Whether the schedule keeps fixed times across a clock change:
    /// neither its minute nor its hour field holds `*` or a step.
    pub fn keeps_fixed_times(&self) -> bool {
        self.text
            .split(' ')
            .take(2)
            .all(|f| !f.contains(['*', '/']))
    }

    /// Checks that some date matches the day and month fields, and that
    /// the schedule fires at most `limit` times on a day without a clock
    /// change, in constant time.
    ///
    /// Errors: `schedule.invalid` for a schedule that never fires,
    /// `schedule.too_frequent` above the limit.
    pub fn check(&self, limit: u32) -> Result<()> {
        if !self.shape.fires {
            return Err(invalid(format!(
                "`{}` never fires: no date matches its day and month fields",
                self.text
            )));
        }
        let per_day = self.shape.per_day;
        if per_day > limit {
            return Err(Error::new(
                ErrorCode::ScheduleTooFrequent,
                format!(
                    "`{}` fires {per_day} times a day; this server allows at most {limit} \
                     firings a day (`limits.schedule_firings_per_day`)",
                    self.text,
                ),
            )
            .with_detail(serde_json::json!({ "limit": limit })));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
