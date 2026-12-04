//! The space name of a content item, made from the name the client sent
//! (§2, "Names"; C7, C19).
//!
//! The name the client sent is kept unchanged as the space's external
//! name. The space's own name is made from it once, at creation, and never
//! changed afterwards.

use openseat_types::api::spaces::MAX_EXTERNAL_NAME;
use openseat_types::id::SpaceName;

/// The longest name made from an external name, before any suffix.
pub const MAX_BASE_LEN: usize = 50;

/// What is put in front of a name that does not begin with a letter.
const LETTER_PREFIX: &str = "c-";

/// The name of a space whose external name gives no usable name.
const FALLBACK: &str = "content";

/// How many random names are drawn, in all, before creating is refused.
pub const RANDOM_DRAWS: usize = 5;

/// The characters of a random suffix.
const ALPHABET: &[u8; 36] = b"abcdefghijklmnopqrstuvwxyz0123456789";

/// The length of a random suffix.
const RANDOM_LEN: usize = 6;

/// Whether `name` may be stored as an external name: at most
/// [`MAX_EXTERNAL_NAME`] characters and no control characters. It may be
/// empty.
pub fn external_name_ok(name: &str) -> bool {
    name.chars().count() <= MAX_EXTERNAL_NAME && !name.chars().any(char::is_control)
}

/// The space name made from an external name: lower case; every character
/// a space name may not hold becomes `-`; repeated and outer hyphens are
/// removed; `c-` in front if it does not begin with a letter; cut to
/// [`MAX_BASE_LEN`] characters. `None` when the result is empty, reserved,
/// or has `--` at the third character.
pub fn base_name(external: &str) -> Option<String> {
    let mut out = String::new();
    for c in external.chars().flat_map(char::to_lowercase) {
        let c = if c.is_ascii_lowercase() || c.is_ascii_digit() {
            c
        } else {
            '-'
        };
        if c == '-' && (out.is_empty() || out.ends_with('-')) {
            continue;
        }
        out.push(c);
        // Enough has been seen: the rest would be cut off.
        if out.len() > MAX_BASE_LEN + LETTER_PREFIX.len() {
            break;
        }
    }
    let mut out = out.trim_matches('-').to_owned();
    if out.is_empty() {
        return None;
    }
    if !out.as_bytes()[0].is_ascii_lowercase() {
        out.insert_str(0, LETTER_PREFIX);
    }
    out.truncate(MAX_BASE_LEN);
    let out = out.trim_end_matches('-');
    let name: SpaceName = out.parse().ok()?;
    if name.is_reserved() || name.has_encoded_form() {
        return None;
    }
    Some(out.to_owned())
}

/// Six characters of `[a-z0-9]`, each drawn uniformly from the operating
/// system's random source. `None` if it gives nothing.
pub fn random_suffix() -> Option<String> {
    let mut out = String::with_capacity(RANDOM_LEN);
    // 252 is the largest multiple of 36 that fits a byte: bytes at or
    // above it are discarded, so that every character is equally likely.
    let mut buf = [0u8; 32];
    while out.len() < RANDOM_LEN {
        getrandom::fill(&mut buf).ok()?;
        for b in buf {
            if b < 252 && out.len() < RANDOM_LEN {
                out.push(char::from(ALPHABET[usize::from(b % 36)]));
            }
        }
    }
    Some(out)
}

/// The names to try, in order, for a content item of `external`: the name
/// made from it, then that name with `-2` to `-9`, then
/// [`RANDOM_DRAWS`] names with a hyphen and six random characters. For an
/// external name that gives no usable name, only `content-` with six random
/// characters, [`RANDOM_DRAWS`] times. `random` gives each suffix.
pub fn candidates(external: &str, mut random: impl FnMut() -> Option<String>) -> Vec<String> {
    let mut out = Vec::new();
    let stem = match base_name(external) {
        Some(base) => {
            out.push(base.clone());
            out.extend((2..=9).map(|n| format!("{base}-{n}")));
            base
        }
        None => FALLBACK.to_owned(),
    };
    for _ in 0..RANDOM_DRAWS {
        if let Some(suffix) = random() {
            out.push(format!("{stem}-{suffix}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_made_as_the_design_says() {
        for (external, made) in [
            ("dashboard", Some("dashboard")),
            ("Sales Dashboard", Some("sales-dashboard")),
            ("  my__app!!v2  ", Some("my-app-v2")),
            ("fastapi1", Some("fastapi1")),
            ("2024 report", Some("c-2024-report")),
            ("-x-", Some("x")),
            ("Ünïcode", Some("n-code")),
            ("plumber-env", Some("plumber-env")),
            ("", None),
            ("!!!", None),
            ("日本語", None),
            // Reserved.
            ("admin", None),
            ("API", None),
            ("s", None),
            // Repeated hyphens are removed, so no made name has `--`.
            ("xn--abc", Some("xn-abc")),
            ("ab  cd", Some("ab-cd")),
        ] {
            assert_eq!(base_name(external).as_deref(), made, "{external:?}");
        }
    }

    #[test]
    fn a_long_name_is_cut_and_never_ends_in_a_hyphen() {
        let long = "a".repeat(300);
        assert_eq!(base_name(&long).unwrap().len(), MAX_BASE_LEN);
        let hyphen_at_cut = format!("{}-b", "a".repeat(49));
        let made = base_name(&hyphen_at_cut).unwrap();
        assert_eq!(made, "a".repeat(49));
        let digits = "9".repeat(80);
        let made = base_name(&digits).unwrap();
        assert!(
            made.starts_with("c-") && made.len() == MAX_BASE_LEN,
            "{made}"
        );
        // Every made name, with any suffix, is a valid space name.
        for external in [long.as_str(), digits.as_str(), "Sales Dashboard"] {
            for name in candidates(external, random_suffix) {
                assert!(name.parse::<SpaceName>().is_ok(), "{name}");
            }
        }
    }

    #[test]
    fn the_candidates_are_the_name_its_suffixes_and_random_draws() {
        let mut n = 0;
        let fixed = || {
            n += 1;
            Some(format!("r{n:05}"))
        };
        let names = candidates("dashboard", fixed);
        assert_eq!(names.len(), 9 + RANDOM_DRAWS);
        assert_eq!(names[0], "dashboard");
        assert_eq!(names[1], "dashboard-2");
        assert_eq!(names[8], "dashboard-9");
        assert_eq!(names[9], "dashboard-r00001");
        let empty = candidates("", random_suffix);
        assert_eq!(empty.len(), RANDOM_DRAWS);
        for name in &empty {
            assert!(name.starts_with("content-") && name.len() == 14, "{name}");
            let suffix = &name[8..];
            assert!(
                suffix
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()),
                "{name}"
            );
        }
        // Random names differ.
        let distinct: std::collections::BTreeSet<_> = empty.iter().collect();
        assert_eq!(distinct.len(), RANDOM_DRAWS);
    }

    #[test]
    fn an_external_name_is_checked_as_the_hub_checks_it() {
        assert!(external_name_ok(""));
        assert!(external_name_ok(&"é".repeat(200)));
        assert!(!external_name_ok(&"a".repeat(201)));
        assert!(!external_name_ok("a\nb"));
        assert!(!external_name_ok("a\u{7f}"));
    }
}
