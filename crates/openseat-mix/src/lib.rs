//! The program of an Elixir build's fetch phase (EL-3, EL-23).
//!
//! The Hub reads `mix.lock` and writes what it names to [`FETCH_PLAN`].
//! `openseat-mix fetch` then runs in the build's sandbox, whose only way
//! out is the build's proxy: it downloads the archives of the Hex
//! repository, compares each with its checksum before it opens it, unpacks
//! them into `deps/`, and has `git` fetch the locked commits.
//! `openseat-mix finish` runs at the end of the compile phase and writes
//! [`RELEASE_SCRIPT`] beside the release's own program.
//!
//! What is downloaded was written by strangers, and so was what `finish`
//! finds. Nothing of it is ever run, and neither is `mix`, `elixir` or
//! `erl`; the only program started is `git`.
#![cfg(unix)]

use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::ErrorKind;

mod budget;
mod fetch;
mod finish;
mod git;
mod names;
mod tether;
mod unpack;

pub use fetch::fetch;
pub use finish::finish;
pub use tether::{COMMAND as GIT_COMMAND, run as run_git};

/// The file of the build's scratch directory that holds a [`FetchPlan`].
pub const FETCH_PLAN: &str = "fetch.json";

/// The program of a release that starts it, whatever the release's name.
pub const RELEASE_SCRIPT: &str = "openseat-release";

/// What to fetch, as the Hub read it from `mix.lock`. Every part is
/// checked again here before it becomes a path, an address or an argument.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FetchPlan {
    /// `repositories.hex`: an `https://` address.
    pub repository: String,
    pub hex: Vec<HexPackage>,
    pub git: Vec<GitPackage>,
}

/// A package of the Hex repository.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HexPackage {
    /// The application: the directory in `deps/`.
    pub app: String,
    /// The package: the name of the archive.
    pub name: String,
    pub version: String,
    /// SHA-256 of the archive as it is downloaded.
    pub sha256: String,
}

/// A dependency taken from a Git repository.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitPackage {
    /// The application: the directory in `deps/`.
    pub app: String,
    pub url: String,
    /// The full commit.
    pub rev: String,
    /// The only path of the repository that is checked out.
    pub sparse: Option<String>,
}

/// The error codes of the Hub that this program ends with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code {
    PackageBuildFailed,
    UnsupportedSource,
    RepositoryDenied,
    RepositoryUnreachable,
    DiskLimit,
    DiskLow,
}

impl Code {
    pub const ALL: [Code; 6] = [
        Code::PackageBuildFailed,
        Code::UnsupportedSource,
        Code::RepositoryDenied,
        Code::RepositoryUnreachable,
        Code::DiskLimit,
        Code::DiskLow,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Code::PackageBuildFailed => "restore.package_build_failed",
            Code::UnsupportedSource => "restore.unsupported_source",
            Code::RepositoryDenied => "restore.repository_denied",
            Code::RepositoryUnreachable => "restore.repository_unreachable",
            Code::DiskLimit => "restore.disk_limit",
            Code::DiskLow => "restore.disk_low",
        }
    }
}

/// The longest name that a message repeats, and the longest line of an
/// error. Both are measured as written, after escaping.
const MAX_QUOTED: usize = 200;
const MAX_LINE: usize = 8 * 1024 - 64;

/// A stranger's text for a message: control characters are written out, and
/// it is cut after [`MAX_QUOTED`] bytes of that.
fn quoted(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        let written = c.escape_debug();
        if out.len() + written.clone().map(char::len_utf8).sum::<usize>() > MAX_QUOTED {
            out.push_str("...");
            break;
        }
        out.extend(written);
    }
    out
}

/// Why the program ends with status 1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub code: Code,
    pub message: String,
}

impl Failure {
    fn new(code: Code, message: impl Into<String>) -> Failure {
        Failure {
            code,
            message: message.into(),
        }
    }

    /// A fault of the file system. A full disk has a code of its own.
    fn io(what: &str, error: &std::io::Error) -> Failure {
        match error.kind() {
            ErrorKind::StorageFull => Failure::new(
                Code::DiskLow,
                format!("{what}: the disk of the build is full. The operator frees space on it"),
            ),
            ErrorKind::QuotaExceeded => Failure::new(
                Code::DiskLimit,
                format!("{what}: the build has used all the space it may use"),
            ),
            _ => Failure::new(Code::PackageBuildFailed, format!("{what}: {error}")),
        }
    }
}

/// One line of at most 8 KiB, whatever a stranger's text in the message holds.
impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: ", self.code.as_str())?;
        let mut length = 0;
        for c in self.message.chars() {
            length += if c.is_control() {
                c.escape_default().len()
            } else {
                c.len_utf8()
            };
            if length > MAX_LINE {
                return f.write_str("...");
            }
            if c.is_control() {
                write!(f, "{}", c.escape_default())?;
            } else {
                write!(f, "{c}")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_is_cut_by_its_written_length() {
        assert_eq!(quoted("lib/a\n"), "lib/a\\n");
        for text in ["\u{1}", "x", "\u{e9}", "\u{202e}"] {
            let written = quoted(&text.repeat(1_000_000));
            assert!(written.len() <= MAX_QUOTED + 3, "{written}");
            assert!(written.len() > MAX_QUOTED - 10 && written.ends_with("..."));
            let line = Failure::new(Code::DiskLow, text.repeat(1_000_000)).to_string();
            assert!(line.len() <= 8 * 1024 - "openseat-mix: \n".len());
        }
    }

    #[test]
    fn a_full_disk_has_its_own_code_and_a_message_is_one_line() {
        let code = |kind: ErrorKind| Failure::io("cannot unpack `a`", &kind.into()).code;
        assert_eq!(code(ErrorKind::StorageFull), Code::DiskLow);
        assert_eq!(code(ErrorKind::QuotaExceeded), Code::DiskLimit);
        assert_eq!(code(ErrorKind::NotADirectory), Code::PackageBuildFailed);
        let failure = Failure::new(Code::DiskLow, "a\nopenseat-mix: x\u{1b}[2J\r\u{9b}");
        assert_eq!(
            failure.to_string(),
            "restore.disk_low: a\\nopenseat-mix: x\\u{1b}[2J\\r\\u{9b}"
        );
    }
}
