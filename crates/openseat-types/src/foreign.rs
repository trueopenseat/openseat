//! Foreign bundles: archives made by another product's publishing tools,
//! such as a Posit Connect bundle. A converter describes how one becomes a
//! Hub bundle; the Hub checks the description and does the work in the
//! deployment's `convert` phase.

use crate::ports::FileEntry;
use std::collections::BTreeMap;

/// Turns the contents of a foreign archive into a description of the Hub
/// bundle to assemble. A pure function of the file list and the files it
/// reads: no other input, no clock, no network.
pub trait ForeignConverter: Send + Sync {
    /// The format the converter reads, as `?format=` names it: `connect`.
    fn format(&self) -> &str;

    /// Describes the conversion. `read(path, max_bytes)` returns a file's
    /// content, or `None` if it is absent or larger than `max_bytes`.
    fn describe(
        &self,
        files: &[FileEntry],
        read: &dyn Fn(&str, u64) -> Option<Vec<u8>>,
    ) -> Result<Conversion, Refusal>;
}

/// What the Hub is to make of a foreign archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conversion {
    /// The Hub content type, such as `fastapi`.
    pub content_type: String,
    /// The type settings, as `[runtime]` holds them.
    pub type_settings: BTreeMap<String, String>,
    /// The language and its version, such as `("python", "3.13.18")`.
    pub interpreter: Option<(String, String)>,
    /// Files the converter made: the project file, a generated `renv.lock`.
    /// A file here replaces one of the same path in the archive.
    pub add_files: Vec<(String, Vec<u8>)>,
    /// The archive's files that go into the bundle, by their path in the
    /// file list.
    pub keep_files: Vec<String>,
    pub lock: Lock,
    /// Lines for the deployment log.
    pub notes: Vec<String>,
}

/// Where the bundle's lockfile comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lock {
    /// The archive has one, at this path.
    InBundle(String),
    /// The converter wrote one; it is among `add_files`.
    Generated,
    /// A Python lockfile, taken from the space's active version when its
    /// package file and Python version are the same, else resolved by the
    /// Hub from the package file.
    ReusePythonOrResolve {
        package_file: String,
        python: String,
    },
    /// None is needed.
    None,
}

/// Why an archive cannot be converted. It becomes the deployment's error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    /// A stable code, such as `connect.manifest_invalid`.
    pub code: String,
    /// What the publisher can do about it.
    pub message: String,
    /// What the refusal is about: a manifest field, a line, package names.
    pub detail: Option<String>,
}
