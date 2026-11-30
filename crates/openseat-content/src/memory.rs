//! A bundle held in memory: a file list and the content of some of its
//! files. The Hub's detect request builds one from what `openseat init`
//! sent; tests build them from fixtures.

use openseat_types::ports::{BundleFacts, FileEntry};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The mode given to a file whose mode is not stated.
const DEFAULT_MODE: u32 = 0o644;

/// One entry of a [`BundleListing`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListedFile {
    pub path: String,
    /// In bytes. Left out: the length of the content given for the path, or
    /// zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// The permission bits. Left out: `0o644`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
}

/// A file list with the content of small text files, as JSON carries it:
/// the body of a detect request, and the `files.json` of a test fixture.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleListing {
    pub files: Vec<ListedFile>,
    /// Path to content. A path that is not in `files` is ignored.
    #[serde(default)]
    pub contents: BTreeMap<String, String>,
}

/// An in-memory [`BundleFacts`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemoryBundle {
    files: Vec<FileEntry>,
    contents: BTreeMap<String, Vec<u8>>,
}

impl MemoryBundle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a file with its content, or replaces it.
    #[must_use]
    pub fn with_file(mut self, path: impl Into<String>, content: impl Into<Vec<u8>>) -> Self {
        let path = path.into();
        let content = content.into();
        self.list(path.clone(), content.len() as u64, DEFAULT_MODE);
        self.contents.insert(path, content);
        self
    }

    /// Adds a file that is listed but whose content is not held, as for a
    /// file `openseat init` did not send.
    #[must_use]
    pub fn with_listed(mut self, path: impl Into<String>, size: u64, mode: u32) -> Self {
        let path = path.into();
        self.contents.remove(&path);
        self.list(path, size, mode);
        self
    }

    fn list(&mut self, path: String, size: u64, mode: u32) {
        match self.files.iter_mut().find(|f| f.path == path) {
            Some(entry) => {
                entry.size = size;
                entry.mode = mode;
            }
            None => self.files.push(FileEntry { path, size, mode }),
        }
    }

    /// Builds the bundle a listing describes. Where a path is listed more
    /// than once, the last entry counts.
    pub fn from_listing(listing: BundleListing) -> Self {
        let mut bundle = Self::new();
        for file in listing.files {
            let size = file
                .size
                .or_else(|| listing.contents.get(&file.path).map(|c| c.len() as u64))
                .unwrap_or(0);
            bundle.list(file.path, size, file.mode.unwrap_or(DEFAULT_MODE));
        }
        for (path, content) in listing.contents {
            if bundle.files.iter().any(|f| f.path == path) {
                bundle.contents.insert(path, content.into_bytes());
            }
        }
        bundle
    }

    /// Reads a listing from JSON.
    pub fn from_json(text: &str) -> serde_json::Result<Self> {
        serde_json::from_str::<BundleListing>(text).map(Self::from_listing)
    }
}

impl BundleFacts for MemoryBundle {
    fn files(&self) -> &[FileEntry] {
        &self.files
    }

    fn read(&self, path: &str, max_bytes: u64) -> Option<Vec<u8>> {
        let content = self.contents.get(path)?;
        (content.len() as u64 <= max_bytes).then(|| content.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_listed_with_the_size_of_its_content() {
        let bundle = MemoryBundle::new().with_file("app.py", "print(1)\n");
        assert_eq!(
            bundle.files(),
            [FileEntry {
                path: "app.py".into(),
                size: 9,
                mode: 0o644
            }]
        );
        assert_eq!(bundle.read("app.py", 9).unwrap(), b"print(1)\n");
    }

    #[test]
    fn a_file_over_the_size_asked_for_is_not_read() {
        let bundle = MemoryBundle::new().with_file("big", vec![0u8; 100]);
        assert!(bundle.read("big", 99).is_none());
        assert!(bundle.read("big", 100).is_some());
    }

    #[test]
    fn a_listed_file_without_content_is_not_read() {
        let bundle = MemoryBundle::new().with_listed("data.csv", 5_000_000, 0o600);
        assert_eq!(bundle.files()[0].size, 5_000_000);
        assert!(bundle.read("data.csv", u64::MAX).is_none());
        assert!(bundle.read("absent", u64::MAX).is_none());
    }

    #[test]
    fn adding_a_file_twice_keeps_one_entry() {
        let bundle = MemoryBundle::new()
            .with_file("a", "one")
            .with_file("a", "three")
            .with_listed("b", 1, 0o644)
            .with_file("b", "xy");
        assert_eq!(bundle.files().len(), 2);
        assert_eq!(bundle.files()[0].size, 5);
        assert_eq!(bundle.read("b", 10).unwrap(), b"xy");
    }

    #[test]
    fn a_listing_is_read_from_json() {
        let bundle = MemoryBundle::from_json(
            r#"{
                "files": [
                    {"path": "uv.lock"},
                    {"path": "run.sh", "mode": 493},
                    {"path": "data.bin", "size": 4096}
                ],
                "contents": {"uv.lock": "version = 1\n", "not-listed": "x"}
            }"#,
        )
        .unwrap();
        assert_eq!(bundle.files().len(), 3);
        assert_eq!(bundle.files()[0].size, 12);
        assert_eq!(bundle.files()[1].mode, 0o755);
        assert_eq!(bundle.files()[2].size, 4096);
        assert!(bundle.read("not-listed", 100).is_none());
        assert!(bundle.read("data.bin", 10_000).is_none());
    }

    #[test]
    fn a_listing_with_an_unknown_key_is_refused() {
        assert!(MemoryBundle::from_json(r#"{"files": [], "extra": 1}"#).is_err());
        assert!(MemoryBundle::from_json(r#"{"files": [{"path": "a", "kind": 1}]}"#).is_err());
        assert!(MemoryBundle::from_json("[]").is_err());
    }
}
