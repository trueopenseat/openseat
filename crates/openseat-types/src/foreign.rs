//! Converting a foreign bundle: an archive made for another program, held
//! by the Hub until a deployment turns it into a bundle of its own (stage
//! 3b). A converter only describes the result; the deployer checks the
//! description, assembles the bundle and stores it.

use crate::error::ErrorCode;
use crate::ports::FileEntry;

/// Reads a file of the held archive: its content, or `None` when it is
/// absent or larger than the limit in bytes.
pub type ReadFile<'a> = &'a dyn Fn(&str, u64) -> Option<Vec<u8>>;

/// Turns archives of one format into a description of a bundle.
pub trait ForeignConverter: Send + Sync {
    /// The format, as `?format=` names it, for example `connect`.
    fn format(&self) -> &str;

    /// Describes the bundle to make from the archive's files.
    fn describe(&self, files: &[FileEntry], read: ReadFile<'_>) -> Result<Conversion, Refusal>;
}

/// The bundle a converter asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conversion {
    /// The content type of the new bundle.
    pub content_type: String,
    /// The `[runtime]` table, without the interpreter.
    pub type_settings: std::collections::BTreeMap<String, String>,
    /// The language and version, for example `("python", "3.12")`; written
    /// to `[runtime]` under the language's name.
    pub interpreter: Option<(String, String)>,
    /// Files the converter writes. One of the same name as a kept file
    /// wins. An `openseat.toml` here is taken as the project file, with
    /// the space's own name; without one the Hub writes it.
    pub add_files: Vec<(String, Vec<u8>)>,
    /// Files of the archive that go into the bundle unchanged.
    pub keep_files: Vec<String>,
    pub lock: Lock,
    /// Lines for the deployment log.
    pub notes: Vec<String>,
}

/// Where the new bundle's lockfile comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lock {
    /// A file of the archive.
    InBundle(String),
    /// One of the added files.
    Generated,
    /// A lockfile from the space's last environment that fits, or one
    /// resolved from the package file in a build sandbox.
    ReusePythonOrResolve {
        package_file: String,
        python: String,
        /// Requirement lines the content type needs and the package file
        /// lacks, because the other program supplies them itself (Connect
        /// its ASGI server): resolved with the package file, unpinned.
        /// Each must pass `requirements::check`. The package file itself
        /// is not changed.
        add_requirements: Vec<String>,
    },
    /// The type needs none.
    None,
}

/// Why an archive cannot be converted: the deployment fails with this.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub code: ErrorCode,
    pub message: String,
    pub detail: Option<String>,
}

impl Refusal {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            detail: None,
        }
    }
}
