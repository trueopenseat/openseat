//! Errors of this crate. They are for the operator and for the Hub's log:
//! none of them is returned by the API as it is, so they carry no error code.

use std::fmt;
use std::path::PathBuf;

#[derive(Debug)]
pub enum Error {
    /// A key file or the keys directory cannot be used. The message says
    /// what to do.
    KeyFile { path: PathBuf, message: String },
    /// A stored value names a key that is not in the keys directory.
    UnknownKey { key_id: String },
    /// A stored value does not open: it was changed, it was sealed for
    /// another place, or it is not a sealed value at all.
    NotOpened,
    /// The operating system gave no random bytes.
    Random,
}

impl Error {
    pub(crate) fn key_file(path: impl Into<PathBuf>, message: impl Into<String>) -> Self {
        Error::KeyFile {
            path: path.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::KeyFile { path, message } => write!(f, "{}: {message}", path.display()),
            Error::UnknownKey { key_id } => write!(
                f,
                "the value was sealed with secret-encryption key {key_id}, which is not in the \
                 keys directory; put the file secret-{key_id}.key back"
            ),
            Error::NotOpened => f.write_str(
                "the sealed value does not open: it was changed or belongs to another secret; \
                 set the secret again",
            ),
            Error::Random => f.write_str("the operating system gave no random bytes; try again"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;
