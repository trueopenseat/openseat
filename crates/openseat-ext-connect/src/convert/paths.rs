//! Paths: the archive's member names and the paths a manifest names.
//!
//! Every path from a Connect bundle comes from the publisher's machine. It
//! is checked here before it is kept, written into the project file, or
//! named in a command.

use super::{Refusal, codes, refusal, shown};
use openseat_types::ports::FileEntry;
use std::collections::BTreeMap;

/// The longest path accepted, as the Hub's archive check has it.
const MAX_PATH: usize = 1024;
/// The longest name of one file or directory.
const MAX_COMPONENT: usize = 255;

/// Drops every leading `./`, as R's client writes member names.
pub(crate) fn normalise(raw: &str) -> &str {
    let mut path = raw;
    while let Some(rest) = path.strip_prefix("./") {
        path = rest;
    }
    path
}

/// Why a path is not a plain relative path inside the bundle, if it is not.
pub(crate) fn relative_problem(path: &str) -> Option<&'static str> {
    if path.is_empty() {
        return Some("is empty");
    }
    if path.len() > MAX_PATH {
        return Some("is longer than 1024 bytes");
    }
    if path.starts_with('/') {
        return Some("is an absolute path");
    }
    if path.contains('\\') {
        return Some("holds a backslash; write paths with `/`");
    }
    if path.chars().any(char::is_control) {
        return Some("holds a control character");
    }
    for part in path.split('/') {
        match part {
            "" => return Some("has an empty part"),
            "." => return Some("has a `.` part"),
            ".." => return Some("leads outside the bundle with `..`"),
            _ if part.len() > MAX_COMPONENT => return Some("has a name longer than 255 bytes"),
            _ => {}
        }
    }
    None
}

/// Why a path the manifest names cannot be used, if it cannot: the rules of
/// [`relative_problem`], no leading `-`, and none of the names the Hub
/// reserves.
pub(crate) fn manifest_path_problem(path: &str) -> Option<&'static str> {
    if let Some(problem) = relative_problem(path) {
        return Some(problem);
    }
    if path.starts_with('-') {
        return Some("begins with `-`");
    }
    if is_reserved(path) {
        return Some("is a name the Hub reserves (`.openseat…`)");
    }
    None
}

/// Whether the Hub keeps the name for itself: a first part that begins
/// with `.openseat`.
pub(crate) fn is_reserved(path: &str) -> bool {
    path.split('/')
        .next()
        .is_some_and(|first| first.starts_with(".openseat"))
}

/// Why a path cannot be a type setting, if it cannot. Content types accept
/// only letters, digits and `._-/` in a path setting, because the value
/// reaches a command line.
pub(crate) fn setting_path_problem(path: &str) -> Option<&'static str> {
    if path == "." {
        return None;
    }
    if let Some(problem) = manifest_path_problem(path) {
        return Some(problem);
    }
    let allowed = |c: char| c.is_ascii_alphanumeric() || "._-/".contains(c);
    if !path.chars().all(allowed) {
        return Some("may hold only letters, digits and `._-/` here; rename the file");
    }
    None
}

/// Checks a path a manifest field names: normalised, checked, and present
/// in the archive. Returns the normalised path.
pub(crate) fn named_file(archive: &Archive<'_>, field: &str, raw: &str) -> Result<String, Refusal> {
    let path = normalise(raw);
    if let Some(problem) = setting_path_problem(path) {
        return Err(field_refusal(field, raw, problem));
    }
    if !archive.has(path) {
        return Err(refusal(
            codes::MANIFEST_INVALID,
            format!(
                "manifest.json: `{field}` names `{}`, which is not in the bundle",
                shown(raw)
            ),
            Some(field.to_owned()),
        ));
    }
    Ok(path.to_owned())
}

pub(crate) fn field_refusal(field: &str, raw: &str, problem: &str) -> Refusal {
    refusal(
        codes::MANIFEST_INVALID,
        format!("manifest.json: `{field}` {problem}: `{}`", shown(raw)),
        Some(field.to_owned()),
    )
}

/// The archive's files by their normalised path. Directory members are
/// left out.
pub(crate) struct Archive<'a> {
    files: BTreeMap<String, &'a FileEntry>,
}

impl<'a> Archive<'a> {
    pub(crate) fn list(entries: &'a [FileEntry]) -> Result<Self, Refusal> {
        let mut files = BTreeMap::new();
        for entry in entries {
            let path = normalise(&entry.path);
            // A directory member, as R writes them: `./img/`, or `.` alone.
            if path.is_empty() || path == "." || path.ends_with('/') {
                continue;
            }
            if let Some(problem) = relative_problem(path) {
                return Err(refusal(
                    codes::MANIFEST_INVALID,
                    format!(
                        "the archive's member `{}` {problem}. Publish again from a directory \
                         without such names",
                        shown(&entry.path)
                    ),
                    Some("archive".to_owned()),
                ));
            }
            if files.insert(path.to_owned(), entry).is_some() {
                return Err(refusal(
                    codes::MANIFEST_INVALID,
                    format!("the archive holds `{}` twice", shown(path)),
                    Some("archive".to_owned()),
                ));
            }
        }
        Ok(Self { files })
    }

    pub(crate) fn has(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }

    pub(crate) fn size(&self, path: &str) -> Option<u64> {
        self.files.get(path).map(|entry| entry.size)
    }

    /// The file's content, read under the name the file list gave it.
    pub(crate) fn read(
        &self,
        read: openseat_types::foreign::ReadFile<'_>,
        path: &str,
        max_bytes: u64,
    ) -> Option<Vec<u8>> {
        let entry = self.files.get(path)?;
        if entry.size > max_bytes {
            return None;
        }
        read(&entry.path, max_bytes)
    }

    pub(crate) fn paths(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leading_dot_slashes_are_dropped() {
        assert_eq!(normalise("./app.R"), "app.R");
        assert_eq!(normalise("././img/a.svg"), "img/a.svg");
        assert_eq!(normalise("a/./b"), "a/./b");
    }

    #[test]
    fn unsafe_paths_are_named() {
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "a/../../x",
            "a//b",
            "a/./b",
            "a\\b",
            "a\nb",
        ] {
            assert!(relative_problem(bad).is_some(), "{bad:?}");
        }
        assert!(relative_problem(&"a/".repeat(600)).is_some());
        assert!(relative_problem(&"x".repeat(256)).is_some());
        assert_eq!(relative_problem("img/a b.svg"), None);
        assert!(manifest_path_problem("--help").is_some());
        assert!(manifest_path_problem(".openseat/x").is_some());
        assert!(manifest_path_problem(".openseat-env.json").is_some());
        assert_eq!(manifest_path_problem("docs/-x"), None);
        assert!(setting_path_problem("my report.qmd").is_some());
        assert!(setting_path_problem("a;rm -rf.R").is_some());
        assert_eq!(setting_path_problem("."), None);
        assert_eq!(setting_path_problem("sub/report.qmd"), None);
    }
}
