//! Choosing an installed interpreter for a version or a constraint.
//!
//! The operator lists what is installed; nothing is scanned or downloaded.
//! A plain version picks that exact version if listed, else the newest
//! listed patch release of the same minor version. A constraint such as
//! `>=3.11` picks the newest listed version that satisfies it.

use crate::backend::Interpreter;
use openseat_types::error::{Error, ErrorCode, Result};
use std::cmp::Ordering;

/// A release version: numbers separated by dots.
#[derive(Clone, Debug)]
pub struct Version(Vec<u64>);

impl PartialEq for Version {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Version {}

impl Version {
    /// Parses `3`, `3.12` or `3.12.4`. Pre-releases and other suffixes are
    /// not versions an operator lists, and are refused.
    pub fn parse(text: &str) -> Option<Self> {
        let parts: Option<Vec<u64>> = text
            .trim()
            .split('.')
            .map(|part| {
                if part.is_empty() || part.len() > 9 || !part.bytes().all(|b| b.is_ascii_digit()) {
                    None
                } else {
                    part.parse().ok()
                }
            })
            .collect();
        parts.filter(|p| !p.is_empty() && p.len() <= 4).map(Self)
    }

    fn part(&self, n: usize) -> u64 {
        self.0.get(n).copied().unwrap_or(0)
    }

    /// Whether the first `n` parts equal those of `other`.
    fn same_prefix(&self, other: &Version, n: usize) -> bool {
        (0..n).all(|i| self.part(i) == other.part(i))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        // Missing parts count as zero: 3.12 equals 3.12.0.
        let len = self.0.len().max(other.0.len());
        (0..len)
            .map(|i| self.part(i).cmp(&other.part(i)))
            .find(|o| o.is_ne())
            .unwrap_or(Ordering::Equal)
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Clause {
    /// `==3.12.*`: the given parts must be equal.
    Prefix(Version),
    Equal(Version),
    NotEqual(Version),
    NotPrefix(Version),
    AtLeast(Version),
    AtMost(Version),
    Above(Version),
    Below(Version),
    /// `~=3.11.2`: at least this, and the same but for the last part.
    Compatible(Version),
}

impl Clause {
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (op, rest) = ["~=", "==", "!=", ">=", "<=", ">", "<"]
            .iter()
            .find_map(|op| text.strip_prefix(op).map(|rest| (*op, rest.trim())))?;
        if let Some(prefix) = rest.strip_suffix(".*") {
            let version = Version::parse(prefix)?;
            return match op {
                "==" => Some(Clause::Prefix(version)),
                "!=" => Some(Clause::NotPrefix(version)),
                _ => None,
            };
        }
        let version = Version::parse(rest)?;
        Some(match op {
            "~=" if version.0.len() >= 2 => Clause::Compatible(version),
            "~=" => return None,
            "==" => Clause::Equal(version),
            "!=" => Clause::NotEqual(version),
            ">=" => Clause::AtLeast(version),
            "<=" => Clause::AtMost(version),
            ">" => Clause::Above(version),
            _ => Clause::Below(version),
        })
    }

    fn allows(&self, v: &Version) -> bool {
        match self {
            Clause::Prefix(p) => v.same_prefix(p, p.0.len()),
            Clause::NotPrefix(p) => !v.same_prefix(p, p.0.len()),
            Clause::Equal(e) => v == e,
            Clause::NotEqual(e) => v != e,
            Clause::AtLeast(m) => v >= m,
            Clause::AtMost(m) => v <= m,
            Clause::Above(m) => v > m,
            Clause::Below(m) => v < m,
            Clause::Compatible(m) => v >= m && v.same_prefix(m, m.0.len() - 1),
        }
    }
}

/// What a plan or a lockfile asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Wanted {
    /// A plain version such as `3.12` or `4.4.1`.
    Plain(Version),
    /// A set of clauses that must all hold, such as `>=3.11,<3.14`.
    Constraint(Vec<Clause>),
}

fn parse_wanted(text: &str) -> Option<Wanted> {
    let text = text.trim();
    if let Some(version) = Version::parse(text) {
        return Some(Wanted::Plain(version));
    }
    let clauses: Option<Vec<Clause>> = text.split(',').map(Clause::parse).collect();
    clauses.filter(|c| !c.is_empty()).map(Wanted::Constraint)
}

/// Picks the Rust toolchain for what a definition asks, among the listed.
///
/// `None` and `stable` give the newest listed release. A release version
/// fits as `match_interpreter` fits one (`1.97` takes the newest `1.97.x`),
/// and a constraint such as `>=1.80` takes the newest release that meets it.
/// `beta` and `nightly-YYYY-MM-DD` fit only an entry whose `version` is
/// exactly that text. Fails with `restore.interpreter_unavailable`, listing
/// what is listed.
pub fn match_toolchain(wanted: Option<&str>, installed: &[Interpreter]) -> Result<Interpreter> {
    let wanted = wanted.map(str::trim).filter(|w| !w.is_empty());
    match wanted {
        None | Some("stable") => installed
            .iter()
            .filter_map(|i| Version::parse(&i.version).map(|v| (v, i)))
            .max_by(|a, b| a.0.cmp(&b.0))
            .map(|(_, i)| i.clone())
            .ok_or_else(|| {
                match_interpreter("Rust", ">=0", installed)
                    .err()
                    .unwrap_or_else(|| {
                        Error::new(
                            ErrorCode::RestoreInterpreterUnavailable,
                            "no Rust release is listed. The operator adds an `[[interpreters.rust]]` entry",
                        )
                    })
            }),
        Some(name) if name == "beta" || name.starts_with("nightly-") => installed
            .iter()
            .find(|i| i.version == name)
            .cloned()
            .ok_or_else(|| {
                match_interpreter("Rust", name, installed).err().unwrap_or_else(|| {
                    Error::new(
                        ErrorCode::RestoreInterpreterUnavailable,
                        format!("no Rust toolchain `{name}` is listed"),
                    )
                })
            }),
        Some(other) => match_interpreter("Rust", other, installed),
    }
}

/// Picks the interpreter for `wanted` among `installed`.
///
/// `language` is `Python` or `R`, for the message. Fails with
/// `restore.interpreter_unavailable`, listing what is installed.
pub fn match_interpreter(
    language: &str,
    wanted: &str,
    installed: &[Interpreter],
) -> Result<Interpreter> {
    let unavailable = |why: String| {
        let versions: Vec<&str> = installed.iter().map(|i| i.version.as_str()).collect();
        let listed = if versions.is_empty() {
            "none is listed".to_owned()
        } else {
            format!("listed: {}", versions.join(", "))
        };
        Error::new(
            ErrorCode::RestoreInterpreterUnavailable,
            format!(
                "{why} ({listed}). Install a matching {language} and add it to `interpreters` \
                 in the server configuration, or change the version the bundle asks for"
            ),
        )
        .with_detail(serde_json::json!({ "wanted": wanted, "installed": versions }))
    };
    let Some(parsed) = parse_wanted(wanted) else {
        return Err(unavailable(format!(
            "`{wanted}` is not a {language} version or constraint this server understands"
        )));
    };
    // Entries whose version cannot be read are skipped, not guessed at.
    let known = installed
        .iter()
        .filter_map(|i| Version::parse(&i.version).map(|v| (v, i)));
    let best = match &parsed {
        Wanted::Plain(want) => {
            let mut exact = None;
            let mut same_minor: Option<(Version, &Interpreter)> = None;
            for (version, interpreter) in known {
                if version.0 == want.0 {
                    exact = Some(interpreter);
                    break;
                }
                // A version without a minor part names no minor version.
                if want.0.len() >= 2
                    && version.same_prefix(want, 2)
                    && want.0.len() <= 3
                    && same_minor.as_ref().is_none_or(|(best, _)| version > *best)
                {
                    same_minor = Some((version, interpreter));
                }
            }
            exact.or(same_minor.map(|(_, i)| i))
        }
        Wanted::Constraint(clauses) => known
            .filter(|(version, _)| clauses.iter().all(|c| c.allows(version)))
            .max_by(|a, b| a.0.cmp(&b.0))
            .map(|(_, i)| i),
    };
    best.cloned()
        .ok_or_else(|| unavailable(format!("no installed {language} matches `{wanted}`")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn installed(versions: &[&str]) -> Vec<Interpreter> {
        versions
            .iter()
            .map(|v| Interpreter {
                version: (*v).to_owned(),
                path: format!("/opt/python/{v}/bin/python3").into(),
            })
            .collect()
    }

    fn pick(wanted: &str, versions: &[&str]) -> std::result::Result<String, Error> {
        match_interpreter("Python", wanted, &installed(versions)).map(|i| i.version)
    }

    #[test]
    fn the_exact_version_wins_when_listed() {
        let list = ["3.12.1", "3.12.9", "3.13.0"];
        assert_eq!(pick("3.12.1", &list).unwrap(), "3.12.1");
    }

    #[test]
    fn otherwise_the_newest_patch_of_the_same_minor_version() {
        let list = ["3.12.1", "3.12.10", "3.12.9", "3.13.0"];
        assert_eq!(pick("3.12.4", &list).unwrap(), "3.12.10");
        assert_eq!(pick("3.12", &list).unwrap(), "3.12.10");
    }

    #[test]
    fn another_minor_version_is_never_substituted() {
        let err = pick("3.11.2", &["3.12.1", "3.13.0"]).unwrap_err();
        assert_eq!(err.code, ErrorCode::RestoreInterpreterUnavailable);
        assert!(err.message.contains("3.12.1, 3.13.0"), "{}", err.message);
        assert_eq!(err.detail.unwrap()["installed"][1], "3.13.0");
        // A bare major version names no minor version.
        assert!(pick("3", &["3.12.1"]).is_err());
    }

    #[test]
    fn a_constraint_picks_the_newest_version_that_satisfies_it() {
        let list = ["3.10.14", "3.11.9", "3.12.4", "3.13.1"];
        assert_eq!(pick(">=3.11", &list).unwrap(), "3.13.1");
        assert_eq!(pick(">=3.11,<3.13", &list).unwrap(), "3.12.4");
        assert_eq!(pick(">= 3.11 , < 3.13", &list).unwrap(), "3.12.4");
        assert_eq!(pick("==3.11.*", &list).unwrap(), "3.11.9");
        assert_eq!(pick("~=3.10", &list).unwrap(), "3.13.1");
        assert_eq!(pick("~=3.11.2", &list).unwrap(), "3.11.9");
        assert_eq!(pick(">=3.10,!=3.13.*,!=3.12.4", &list).unwrap(), "3.11.9");
        assert_eq!(pick("<=3.10.14", &list).unwrap(), "3.10.14");
        assert_eq!(pick(">3.12.4", &list).unwrap(), "3.13.1");
        assert_eq!(pick("==3.12.4", &list).unwrap(), "3.12.4");
        assert!(pick(">=3.14", &list).is_err());
        assert!(pick(">=3.13.18", &list).is_err());
    }

    #[test]
    fn what_cannot_be_understood_is_refused_not_guessed() {
        for wanted in [
            "",
            "latest",
            ">=3.11 || <3",
            "3.12rc1",
            "=>3.1",
            "~=3",
            ">=",
            "3..1",
            "==*",
        ] {
            let err = pick(wanted, &["3.12.1"]).unwrap_err();
            assert_eq!(
                err.code,
                ErrorCode::RestoreInterpreterUnavailable,
                "{wanted}"
            );
        }
    }

    #[test]
    fn an_empty_or_unreadable_list_is_said_plainly() {
        let err = pick("3.12", &[]).unwrap_err();
        assert!(err.message.contains("none is listed"));
        // An entry with an unreadable version is never chosen.
        assert!(pick(">=3", &["three"]).is_err());
    }

    #[test]
    fn versions_compare_by_number_not_by_text() {
        let v = |t| Version::parse(t).unwrap();
        assert!(v("3.10") > v("3.9"));
        assert!(v("3.12.10") > v("3.12.9"));
        assert_eq!(v("3.12").cmp(&v("3.12.0")), Ordering::Equal);
        assert!(Version::parse("3.x").is_none());
        assert!(Version::parse("1.2.3.4.5").is_none());
        assert!(Version::parse("99999999999999999999").is_none());
    }
}
