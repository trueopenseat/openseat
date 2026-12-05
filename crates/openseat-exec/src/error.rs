//! What the set of backends and the kinds answer beyond the codes of one
//! operation: an operation a kind does not implement, and a backend that is
//! stopped, missing or not recorded at all.
//!
//! These travel as an ordinary error with a code, so that every operation
//! keeps its `Result`. The detail says which of them it is, and
//! [`Error::of`] reads it back; the Hub maps each to its own code.
//!
//! Until the codes `backend.stopped` and `backend.missing` exist, a stopped
//! or missing backend carries `isolation.protection_missing`: like a
//! backend that cannot be reached, it says nothing about a run, so the
//! runner asks again and never gives the run up; the entry may come back.
//! Something recorded on no backend will not get better by asking again:
//! it carries `instance.lost`, which the runner counts, after the run's
//! time limit, until it gives the run up. [`Error::retryable`] says which
//! is which.

use openseat_types::error::{Error as CodedError, ErrorCode};
use serde::{Deserialize, Serialize};
use std::fmt;

/// The key of the detail that marks one of these errors.
pub const DETAIL_KEY: &str = "backend_error";

/// What the set of backends or a kind refuses with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The kind does not implement the operation.
    Unsupported,
    /// The backend of this name is `stopped`: nothing starts on it.
    Stopped(String),
    /// No backend of this name is configured.
    Missing(String),
    /// Nothing records a backend for what is named (a space, a version, a
    /// run). It is on none.
    Unassigned(String),
    /// The space is recorded on another backend than the one chosen.
    Mismatch { recorded: String, chosen: String },
}

/// The detail as it is serialised.
#[derive(Serialize, Deserialize)]
struct Detail {
    backend_error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chosen: Option<String>,
}

impl Error {
    /// The code the error carries.
    pub const fn code(&self) -> ErrorCode {
        match self {
            Error::Unsupported => ErrorCode::RequestInvalid,
            Error::Stopped(_) | Error::Missing(_) => ErrorCode::IsolationProtectionMissing,
            Error::Unassigned(_) => ErrorCode::InstanceLost,
            Error::Mismatch { .. } => ErrorCode::ConflictRevision,
        }
    }

    /// Whether asking again may give another answer: a stopped backend can
    /// be opened, and a missing entry put back. Nothing else changes by
    /// itself.
    pub const fn retryable(&self) -> bool {
        matches!(self, Error::Stopped(_) | Error::Missing(_))
    }

    /// The error that `error` carries, if it is one of these.
    pub fn of(error: &CodedError) -> Option<Self> {
        let detail: Detail = serde_json::from_value(error.detail.clone()?).ok()?;
        let name = detail.backend.unwrap_or_default();
        match detail.backend_error.as_str() {
            "unsupported" => Some(Error::Unsupported),
            "stopped" => Some(Error::Stopped(name)),
            "missing" => Some(Error::Missing(name)),
            "unassigned" => Some(Error::Unassigned(name)),
            "mismatch" => Some(Error::Mismatch {
                recorded: name,
                chosen: detail.chosen.unwrap_or_default(),
            }),
            _ => None,
        }
    }

    fn detail(&self) -> Detail {
        let (kind, backend, chosen) = match self {
            Error::Unsupported => ("unsupported", None, None),
            Error::Stopped(name) => ("stopped", Some(name.clone()), None),
            Error::Missing(name) => ("missing", Some(name.clone()), None),
            Error::Unassigned(what) => ("unassigned", Some(what.clone()), None),
            Error::Mismatch { recorded, chosen } => {
                ("mismatch", Some(recorded.clone()), Some(chosen.clone()))
            }
        };
        Detail {
            backend_error: kind.to_owned(),
            backend,
            chosen,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Unsupported => f.write_str("this backend cannot do that"),
            Error::Stopped(name) => write!(
                f,
                "the backend `{name}` is stopped: nothing starts on it until an administrator \
                 opens it"
            ),
            Error::Missing(name) => write!(
                f,
                "the backend `{name}` is not configured: put its entry back in `[[backends]]`"
            ),
            Error::Unassigned(what) => write!(f, "{what} is on no backend"),
            Error::Mismatch { recorded, chosen } => write!(
                f,
                "the space is on the backend `{recorded}`, not on `{chosen}`"
            ),
        }
    }
}

impl From<Error> for CodedError {
    fn from(error: Error) -> Self {
        CodedError::new(error.code(), error.to_string()).with_detail(error.detail())
    }
}

/// The error of an operation the kind does not implement.
pub fn unsupported(operation: &str) -> CodedError {
    let error = Error::Unsupported;
    CodedError::new(
        error.code(),
        format!("this backend cannot `{operation}`; only kinds that move spaces can"),
    )
    .with_detail(error.detail())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_error_is_read_back_from_the_coded_error() {
        for error in [
            Error::Unsupported,
            Error::Stopped("a".into()),
            Error::Missing("b".into()),
            Error::Unassigned("version `v`".into()),
            Error::Mismatch {
                recorded: "a".into(),
                chosen: "b".into(),
            },
        ] {
            let coded = CodedError::from(error.clone());
            assert_eq!(coded.code, error.code());
            assert_eq!(Error::of(&coded), Some(error));
        }
        assert_eq!(
            Error::of(&unsupported("take_space")),
            Some(Error::Unsupported)
        );
        // Only a stopped or missing backend may answer otherwise later. A
        // run recorded on no backend does not carry the code the runner
        // asks again for without end.
        assert!(Error::Stopped("a".into()).retryable());
        assert!(Error::Missing("a".into()).retryable());
        let unassigned = Error::Unassigned("the run `r`".into());
        assert!(!unassigned.retryable());
        assert_ne!(unassigned.code(), ErrorCode::IsolationProtectionMissing);
        assert_ne!(unassigned.code(), ErrorCode::RunLost);
        let other = CodedError::new(ErrorCode::InstanceLost, "gone").with_detail(["x"]);
        assert_eq!(Error::of(&other), None);
        assert_eq!(
            Error::of(&CodedError::new(ErrorCode::InstanceLost, "gone")),
            None
        );
    }
}
