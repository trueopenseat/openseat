//! The build rule for the dashboard's Rust sources (frontend design §3.4): text
//! of others reaches the page as text only. The sources are read as tokens, so
//! blanks, line breaks and comments change nothing. What is not known is
//! refused: a file, a macro, an attribute, a tag.
//!
//! The rule is a second barrier, for code that a person writes and another
//! reads. What the module can do in the page is bounded by the check of the
//! glue, and what is foreign in the browser by Trusted Types.

mod files;
mod manifests;
#[cfg(test)]
mod tests;
mod tokens;
mod types;
mod view;

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

/// The way in that a problem was found at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Door {
    Files,
    Manifests,
    Macros,
    Attributes,
    Spelling,
    Names,
    Views,
    Small,
    Types,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Problem {
    pub door: Door,
    /// Below `dashboard/`.
    pub file: String,
    pub what: String,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "dashboard/{}: {}", self.file, self.what)
    }
}

/// How much was read, so that a rule that read nothing does not pass.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Read {
    pub files: usize,
    pub tokens: usize,
}

/// Reads `dashboard` below a repository.
pub fn check(dashboard: &Path) -> Result<Read, Vec<Problem>> {
    let read = check_sources(&files::read(dashboard)?)?;
    types::check(&dashboard.join("../crates/openseat-types"))?;
    Ok(read)
}

/// The files that Git keeps where this rule does not look.
pub use files::tracked;

/// Checks the files by their path below `dashboard/`.
fn check_sources(sources: &BTreeMap<String, String>) -> Result<Read, Vec<Problem>> {
    let mut problems = manifests::check(sources);
    let mut read = Read::default();
    for (file, text) in sources {
        if !file.ends_with(".rs") {
            continue;
        }
        read.files += 1;
        match tokens::read(text) {
            Ok(tokens) => {
                read.tokens += tokens.len();
                problems.extend(tokens::check(file, &tokens));
            }
            Err(what) => problems.push(Problem {
                door: Door::Spelling,
                file: file.clone(),
                what,
            }),
        }
    }
    let mut missing = |file: &str, what: &str| {
        problems.push(Problem {
            door: Door::Files,
            file: file.to_owned(),
            what: what.to_owned(),
        });
    };
    for file in ["app/src/lib.rs", "core/src/lib.rs"] {
        if !sources.contains_key(file) {
            missing(file, "it is not there");
        }
    }
    if read.files == 0 || read.tokens == 0 {
        missing("", "nothing was read");
    }
    if problems.is_empty() {
        Ok(read)
    } else {
        Err(problems)
    }
}
