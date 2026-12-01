//! Durations and sizes as the project file and the configuration write them.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::str::FromStr;

/// A duration with millisecond precision, written as a number and a unit:
/// `ms`, `s`, `m`, `h`, `d`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Duration {
    millis: u64,
}

const DURATION_UNITS: &[(&str, u64)] = &[
    ("d", 86_400_000),
    ("h", 3_600_000),
    ("m", 60_000),
    ("s", 1_000),
    ("ms", 1),
];

impl Duration {
    pub const fn from_millis(millis: u64) -> Self {
        Self { millis }
    }

    pub const fn from_secs(secs: u64) -> Self {
        Self {
            millis: secs * 1_000,
        }
    }

    pub const fn from_mins(mins: u64) -> Self {
        Self::from_secs(mins * 60)
    }

    pub const fn as_millis(self) -> u64 {
        self.millis
    }

    pub const fn as_std(self) -> std::time::Duration {
        std::time::Duration::from_millis(self.millis)
    }
}

/// A text that is not a valid duration or size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseUnitError(String);

impl fmt::Display for ParseUnitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ParseUnitError {}

/// Splits `"10m"` into `10` and `"m"`. Only ASCII digits are a number.
fn split_number(s: &str) -> Option<(u64, &str)> {
    let digits = s.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let number = s[..digits].parse().ok()?;
    Some((number, &s[digits..]))
}

impl FromStr for Duration {
    type Err = ParseUnitError;

    fn from_str(s: &str) -> Result<Self, ParseUnitError> {
        let bad = || {
            ParseUnitError(format!(
                "`{s}` is not a duration: write a whole number and one of ms, s, m, h, d, for example `10m`"
            ))
        };
        let (number, unit) = split_number(s).ok_or_else(bad)?;
        let (_, factor) = DURATION_UNITS
            .iter()
            .find(|(name, _)| *name == unit)
            .ok_or_else(bad)?;
        number
            .checked_mul(*factor)
            .map(Duration::from_millis)
            .ok_or_else(bad)
    }
}

impl fmt::Display for Duration {
    /// Prints with the largest unit that divides the value exactly.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (name, factor) in DURATION_UNITS {
            if self.millis.is_multiple_of(*factor) && (self.millis != 0 || *factor == 1_000) {
                return write!(f, "{}{name}", self.millis / factor);
            }
        }
        write!(f, "{}ms", self.millis)
    }
}

/// A size in bytes, written as a whole number and a binary unit: `B`, `KiB`,
/// `MiB`, `GiB`, `TiB`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ByteSize {
    bytes: u64,
}

const SIZE_UNITS: &[(&str, u64)] = &[
    ("TiB", 1 << 40),
    ("GiB", 1 << 30),
    ("MiB", 1 << 20),
    ("KiB", 1 << 10),
    ("B", 1),
];

impl ByteSize {
    pub const fn from_bytes(bytes: u64) -> Self {
        Self { bytes }
    }

    pub const fn from_mib(mib: u64) -> Self {
        Self { bytes: mib << 20 }
    }

    pub const fn from_gib(gib: u64) -> Self {
        Self { bytes: gib << 30 }
    }

    pub const fn as_bytes(self) -> u64 {
        self.bytes
    }
}

impl FromStr for ByteSize {
    type Err = ParseUnitError;

    fn from_str(s: &str) -> Result<Self, ParseUnitError> {
        let bad = || {
            ParseUnitError(format!(
                "`{s}` is not a size: write a whole number and one of B, KiB, MiB, GiB, TiB, for example `4GiB`"
            ))
        };
        let (number, unit) = split_number(s).ok_or_else(bad)?;
        let (_, factor) = SIZE_UNITS
            .iter()
            .find(|(name, _)| *name == unit)
            .ok_or_else(bad)?;
        number
            .checked_mul(*factor)
            .map(ByteSize::from_bytes)
            .ok_or_else(bad)
    }
}

impl fmt::Display for ByteSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (name, factor) in SIZE_UNITS {
            if self.bytes.is_multiple_of(*factor) && (self.bytes != 0 || *factor == 1) {
                return write!(f, "{}{name}", self.bytes / factor);
            }
        }
        write!(f, "{}B", self.bytes)
    }
}

macro_rules! serde_as_text {
    ($ty:ty) => {
        impl Serialize for $ty {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let text = String::deserialize(d)?;
                text.parse().map_err(serde::de::Error::custom)
            }
        }
    };
}

serde_as_text!(Duration);
serde_as_text!(ByteSize);

/// Reads a decimal number in a way that works whatever JSON features the
/// build has. A dependency that switches on `serde_json`'s
/// `arbitrary_precision` changes how numbers reach a type read through a
/// tagged enum: they arrive as a map, and a plain `f64` field refuses them.
/// Reading through `serde_json::Number` accepts both forms. Every `f64`
/// field of a serialised type uses this.
pub mod float {
    use serde::de::{Deserializer, Error, MapAccess, Visitor};
    use std::fmt;

    /// The key under which `serde_json` passes a number as text when its
    /// `arbitrary_precision` feature is on.
    const NUMBER_TOKEN: &str = "$serde_json::private::Number";

    struct Float;

    impl<'de> Visitor<'de> for Float {
        type Value = f64;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a number")
        }

        fn visit_f64<E: Error>(self, v: f64) -> Result<f64, E> {
            Ok(v)
        }

        fn visit_i64<E: Error>(self, v: i64) -> Result<f64, E> {
            Ok(v as f64)
        }

        fn visit_u64<E: Error>(self, v: u64) -> Result<f64, E> {
            Ok(v as f64)
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<f64, A::Error> {
            match map.next_entry::<String, String>()? {
                Some((key, text)) if key == NUMBER_TOKEN => text
                    .parse()
                    .map_err(|_| A::Error::custom(format!("`{text}` is not a number"))),
                _ => Err(A::Error::custom("expected a number")),
            }
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
        d.deserialize_any(Float)
    }

    /// The same for an optional field. Use with `#[serde(default)]`.
    pub mod option {
        use serde::de::{Deserializer, Error, Visitor};
        use std::fmt;

        struct Maybe;

        impl<'de> Visitor<'de> for Maybe {
            type Value = Option<f64>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a number or nothing")
            }

            fn visit_none<E: Error>(self) -> Result<Option<f64>, E> {
                Ok(None)
            }

            fn visit_unit<E: Error>(self) -> Result<Option<f64>, E> {
                Ok(None)
            }

            fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Option<f64>, D::Error> {
                super::deserialize(d).map(Some)
            }
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
            d.deserialize_option(Maybe)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_parse() {
        assert_eq!("250ms".parse(), Ok(Duration::from_millis(250)));
        assert_eq!("30s".parse(), Ok(Duration::from_secs(30)));
        assert_eq!("10m".parse(), Ok(Duration::from_mins(10)));
        assert_eq!("2h".parse(), Ok(Duration::from_mins(120)));
        assert_eq!("30d".parse(), Ok(Duration::from_secs(30 * 86_400)));
        assert_eq!("0s".parse(), Ok(Duration::from_millis(0)));
    }

    #[test]
    fn malformed_durations_are_refused() {
        for text in [
            "",
            "10",
            "m",
            "10 m",
            "-5s",
            "1.5h",
            "10M",
            "5min",
            "+5s",
            " 5s",
            "5s ",
            "99999999999999999999s",
            "18446744073709551615d",
        ] {
            assert!(text.parse::<Duration>().is_err(), "{text:?}");
        }
    }

    #[test]
    fn durations_print_in_the_largest_exact_unit() {
        for text in [
            "250ms", "30s", "90s", "10m", "2h", "36h", "30d", "0s", "1500ms",
        ] {
            let d: Duration = text.parse().unwrap();
            assert_eq!(d.to_string(), text);
        }
        assert_eq!(Duration::from_secs(120).to_string(), "2m");
    }

    #[test]
    fn sizes_parse_and_print() {
        assert_eq!("4GiB".parse(), Ok(ByteSize::from_gib(4)));
        assert_eq!("64MiB".parse(), Ok(ByteSize::from_mib(64)));
        assert_eq!("512B".parse(), Ok(ByteSize::from_bytes(512)));
        for text in ["4GiB", "64MiB", "1536MiB", "512B", "0B", "1TiB", "3KiB"] {
            let s: ByteSize = text.parse().unwrap();
            assert_eq!(s.to_string(), text);
        }
    }

    #[test]
    fn malformed_sizes_are_refused() {
        for text in [
            "",
            "4",
            "4GB",
            "4gib",
            "4 GiB",
            "1.5GiB",
            "-1B",
            "GiB",
            "17179869184TiB",
        ] {
            assert!(text.parse::<ByteSize>().is_err(), "{text:?}");
        }
    }

    #[test]
    fn units_are_text_in_json() {
        assert_eq!(
            serde_json::to_string(&Duration::from_mins(5)).unwrap(),
            "\"5m\""
        );
        assert_eq!(
            serde_json::from_str::<ByteSize>("\"2GiB\"").unwrap(),
            ByteSize::from_gib(2)
        );
        assert!(serde_json::from_str::<Duration>("300").is_err());
    }
}
