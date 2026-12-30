//! What the set of backends and the kinds answer beyond the codes of one
//! operation: an operation a kind does not implement, and a backend that is
//! stopped, missing or not recorded at all.
//!
//! These travel as an ordinary error with a code, so that every operation
//! keeps its `Result`. A stopped backend is `backend.stopped`, a missing one
//! `backend.missing` and a space chosen for another backend than its own
//! `backend.mismatch`; the public detail names the backend. An operation a
//! kind does not implement is `request.invalid`. Something recorded on no
//! backend is `instance.lost`: it will not get better by asking again, and
//! the runner gives such a run up after its time limit.
//!
//! Which of these an error is travels apart from what a client sees, in
//! the error's `internal` part, which is never serialised: [`Error::of`]
//! reads it back, and no client can read or forge it.

use openseat_types::error::{Error as CodedError, ErrorCode};
use openseat_types::spec::VolumeMount;
use serde::{Deserialize, Serialize};
use std::fmt;

/// The key of the internal part that marks one of these errors.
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
    /// The kind's part on the host is working on the same thing for
    /// another request (the helper's `busy`, C117(4)): asking again later
    /// can succeed. What is named is what is busy.
    Busy(String),
    /// An operation of a move refused by a rule of the kind before this
    /// call changed anything (the helper's `refused`): asking again gives
    /// the same answer until something changes on the host. What is named
    /// is what was refused.
    Refused(String),
    /// An operation of a move found nothing to work on, and changed
    /// nothing (the helper's `not_found`). What is named is what was
    /// looked for.
    NotFound(String),
}

/// The internal part. Never serialised to a client.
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
            Error::Stopped(_) => ErrorCode::BackendStopped,
            Error::Missing(_) => ErrorCode::BackendMissing,
            Error::Unassigned(_) => ErrorCode::InstanceLost,
            Error::Mismatch { .. } => ErrorCode::BackendMismatch,
            Error::Busy(_) => ErrorCode::DeployInProgress,
            // As every refusal of the helper was before they were told
            // apart: what a client sees does not change.
            Error::Refused(_) | Error::NotFound(_) => ErrorCode::InstanceLost,
        }
    }

    /// Whether asking again may give another answer: a stopped backend can
    /// be opened, a missing entry put back, and what is busy becomes free.
    /// Nothing else changes by itself.
    pub const fn retryable(&self) -> bool {
        matches!(self, Error::Stopped(_) | Error::Missing(_) | Error::Busy(_))
    }

    /// The error that `error` carries, if it is one of these.
    pub fn of(error: &CodedError) -> Option<Self> {
        let detail: Detail = serde_json::from_value(error.internal.clone()?).ok()?;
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
            "busy" => Some(Error::Busy(name)),
            "refused" => Some(Error::Refused(name)),
            "not_found" => Some(Error::NotFound(name)),
            _ => None,
        }
    }

    /// What a client is shown: the backend's name, where there is one
    /// worth showing.
    fn public(&self) -> Option<serde_json::Value> {
        match self {
            Error::Stopped(name) | Error::Missing(name) => {
                Some(serde_json::json!({ "backend": name }))
            }
            Error::Mismatch { recorded, chosen } => {
                Some(serde_json::json!({ "backend": recorded, "chosen": chosen }))
            }
            Error::Unsupported
            | Error::Unassigned(_)
            | Error::Busy(_)
            | Error::Refused(_)
            | Error::NotFound(_) => None,
        }
    }

    /// The error with what marks it, and what a client is shown.
    fn coded(&self, message: String) -> CodedError {
        let mut coded = CodedError::new(self.code(), message);
        coded.detail = self.public();
        coded.internal = serde_json::to_value(self.detail()).ok();
        coded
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
            Error::Busy(what) => ("busy", Some(what.clone()), None),
            Error::Refused(what) => ("refused", Some(what.clone()), None),
            Error::NotFound(what) => ("not_found", Some(what.clone()), None),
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
            Error::Busy(what) => write!(
                f,
                "{what} is being worked on by another request; ask again when it is done"
            ),
            Error::Refused(what) => write!(f, "{what} was refused, and nothing was changed"),
            Error::NotFound(what) => write!(f, "{what} was not found, and nothing was changed"),
        }
    }
}

impl From<Error> for CodedError {
    fn from(error: Error) -> Self {
        error.coded(error.to_string())
    }
}

/// The mark of a refusal for a required protection that the backend lacks
/// (C52). It is not one of [`Error`]: its code is the protection's own.
const PROTECTION: &str = "protection";

/// Marks `error`, the refusal of the set of backends for a protection that
/// the backend `backend` lacks, as made before anything was asked of the
/// backend.
pub(crate) fn mark_protection(mut error: CodedError, backend: &str) -> CodedError {
    error.internal = serde_json::to_value(Detail {
        backend_error: PROTECTION.to_owned(),
        backend: Some(backend.to_owned()),
        chosen: None,
    })
    .ok();
    error
}

/// The mark of a refusal a kind made before it made anything for the
/// start, run or build (C147(1)): nothing was started, and asking again
/// later may go on.
const NOT_STARTED: &str = "not_started";

/// Marks `error` as a kind's refusal made before anything was made (for
/// the kinds, and for the fakes of tests).
pub fn mark_not_started(mut error: CodedError) -> CodedError {
    error.internal = serde_json::to_value(Detail {
        backend_error: NOT_STARTED.to_owned(),
        backend: None,
        chosen: None,
    })
    .ok();
    error
}

/// The refusal of a start whose environment is not on disk: made before
/// anything was started, and asked again by a later start, since a shared
/// directory may only be away for a moment. Visitors read it: it names no
/// path.
pub fn environment_missing() -> CodedError {
    mark_not_started(environment_missing_unmarked())
}

/// [`environment_missing`] as the error alone, for a kind that finds the
/// cause after it made something of the start.
pub(crate) fn environment_missing_unmarked() -> CodedError {
    CodedError::new(
        ErrorCode::BackendEnvironmentMissing,
        "the environment of the space is missing on this node, so nothing was started; a new \
         deployment of the space builds it, and so does an administrator with `openseat admin \
         rebuild --all`",
    )
}

/// The refusal of a start whose environment could not be looked for, as
/// [`environment_missing`]: whether it is there is not known.
pub(crate) fn environment_not_seen() -> CodedError {
    mark_not_started(CodedError::new(
        ErrorCode::BackendRuntimeUnavailable,
        "the data directory does not answer on this node, so the environment of the space could \
         not be looked at and nothing was started; try again shortly",
    ))
}

/// Refuses a spec that names volumes, for a kind that mounts none: the
/// first thing its starts do, so that nothing was made and nothing runs
/// without a volume it was to have.
pub fn refuse_volumes(volumes: &[VolumeMount], kind: &str) -> Result<(), CodedError> {
    if volumes.is_empty() {
        return Ok(());
    }
    Err(mark_not_started(CodedError::new(
        ErrorCode::VolumeUnsupported,
        format!(
            "a backend of the kind `{kind}` has no volumes in this release, and the space mounts \
             {}: unmount them, or move the space to a backend that has volumes",
            volumes.len()
        ),
    )))
}

/// Whether `error` is a refusal made before anything was started: one of
/// the set of backends, made before any backend was asked (the backend is
/// stopped, missing, not the one recorded, not recorded at all, or lacks a
/// protection it requires), or one a kind made before it made anything
/// ([`refused_by_kind_before_start`]). Nothing was made, so nothing is
/// left to stop or remove.
pub fn refused_before_start(error: &CodedError) -> bool {
    matches!(
        backend_error(error).as_deref(),
        Some(
            "stopped"
                | "missing"
                | "unassigned"
                | "mismatch"
                | PROTECTION
                | NOT_STARTED
                | RUNTIME_REFUSED
                | GATE_WAITED
        )
    )
}

/// The mark of a start that failed for a reason that is not the
/// application's (stage 6, §6: the cluster, a node or the Hub), and that
/// may have left something behind: it is no crash, and the instance is
/// stopped as one that started is.
const NO_CRASH: &str = "start_failed_no_crash";

/// Marks `error` as the failure of a start that counts as no crash of the
/// application and may have left something to stop (for the kinds, and
/// for the fakes of tests). One that left nothing is marked with
/// [`mark_not_started`] instead.
pub fn mark_start_no_crash(mut error: CodedError) -> CodedError {
    error.internal = serde_json::to_value(Detail {
        backend_error: NO_CRASH.to_owned(),
        backend: None,
        chosen: None,
    })
    .ok();
    error
}

/// Whether `error` is the failure of a start that is no crash of the
/// application though something may be left of it
/// ([`mark_start_no_crash`]). It is not a refusal made before the start
/// ([`refused_before_start`]): the instance must still be stopped.
pub fn start_failed_without_crash(error: &CodedError) -> bool {
    backend_error(error).as_deref() == Some(NO_CRASH)
}

/// The mark of a start that a kind refused because it refuses its runtime
/// (C149): the refusal stood before the start, or the start was the one
/// let through as the test of the refusal, no source of liveness saw it,
/// and what it made is stopped and removed. Nothing of it is left, and it
/// counts as not started: a run waits for the backend and uses no attempt,
/// an instance's start is no crash.
const RUNTIME_REFUSED: &str = "runtime_refused";

/// Marks `error` as a kind's refusal of its runtime that left nothing
/// started (for the kinds, and for the fakes of tests).
pub fn mark_runtime_refused(mut error: CodedError) -> CodedError {
    error.internal = serde_json::to_value(Detail {
        backend_error: RUNTIME_REFUSED.to_owned(),
        backend: None,
        chosen: None,
    })
    .ok();
    error
}

/// Whether `error` is a kind's refusal of its runtime that left nothing
/// started ([`mark_runtime_refused`]). It is also a refusal made before
/// the start ([`refused_before_start`]).
pub fn refused_for_runtime(error: &CodedError) -> bool {
    matches!(
        backend_error(error).as_deref(),
        Some(RUNTIME_REFUSED | GATE_WAITED)
    )
}

/// The mark of a start that waited, while the sources of liveness were
/// untried, for the start that tested them, and was not made when its
/// wait ran out (C151(2)). It is a refusal of the runtime that left
/// nothing started ([`refused_for_runtime`]), though no refusal stands:
/// nothing is wrong with the backend, and the same start can go on a
/// moment later.
const GATE_WAITED: &str = "runtime_refused_waited";

/// Marks `error` as the answer of a start whose wait for the test of
/// untried sources ran out (for the kinds, and for the fakes of tests).
pub fn mark_waited_at_gate(mut error: CodedError) -> CodedError {
    error.internal = serde_json::to_value(Detail {
        backend_error: GATE_WAITED.to_owned(),
        backend: None,
        chosen: None,
    })
    .ok();
    error
}

/// Whether `error` is the answer of a start whose wait for the test of
/// untried sources ran out ([`mark_waited_at_gate`]). A deployment's
/// candidate so answered is asked once more, and a run so answered is
/// not chosen again at once (C152(4), C152(5)).
pub fn waited_at_gate(error: &CodedError) -> bool {
    backend_error(error).as_deref() == Some(GATE_WAITED)
}

/// Whether `error` is a refusal a kind made before it made anything for
/// the start (C147(1)): a passing state of the host, such as an image's
/// keep tag that could not be added, or a space's data in the middle of a
/// move. Unlike the set's refusals, it says nothing of the backend's
/// configuration: a run so refused is tried again under its job's
/// retries.
pub fn refused_by_kind_before_start(error: &CodedError) -> bool {
    matches!(
        backend_error(error).as_deref(),
        Some(NOT_STARTED | RUNTIME_REFUSED | GATE_WAITED)
    )
}

/// The mark `error` carries, if any.
fn backend_error(error: &CodedError) -> Option<String> {
    let detail: Detail = serde_json::from_value(error.internal.clone()?).ok()?;
    Some(detail.backend_error)
}

/// The mark of a run that started and was then stopped by the set of
/// backends, because the store said its backend was stopped (C59): it is
/// not a refusal before the start, so its caller stores the run's end and
/// only then removes it (C136(1), C128(5)).
const STARTED_STOPPED: &str = "started_stopped";

/// Marks `error` as the answer of a run that started and was stopped.
pub(crate) fn mark_started_stopped(mut error: CodedError, backend: &str) -> CodedError {
    error.internal = serde_json::to_value(Detail {
        backend_error: STARTED_STOPPED.to_owned(),
        backend: Some(backend.to_owned()),
        chosen: None,
    })
    .ok();
    error
}

/// Whether `error` is the answer of a run that started, found its backend
/// stopped, and was stopped: nothing of it runs, and nothing of it was
/// removed.
pub fn started_and_stopped(error: &CodedError) -> bool {
    let Some(internal) = error.internal.clone() else {
        return false;
    };
    serde_json::from_value::<Detail>(internal)
        .is_ok_and(|detail| detail.backend_error == STARTED_STOPPED)
}

/// The mark of a run whose container started, and which its kind then
/// stopped because the kind's own check after the start refused its
/// runtime (C146(4)): the run has run, nothing of it runs any more, and
/// nothing of it was removed. It is not a refusal before the start.
const STARTED_REFUSED: &str = "started_refused";

/// Marks `error`, the refusal of the runtime of the backend `backend`, as
/// the answer of a run that started and that the kind then stopped. A kind
/// marks only a run it has stopped; one it could not stop is answered
/// without the mark, as a start whose outcome is not known.
pub fn mark_started_refused(mut error: CodedError, backend: &str) -> CodedError {
    error.internal = serde_json::to_value(Detail {
        backend_error: STARTED_REFUSED.to_owned(),
        backend: Some(backend.to_owned()),
        chosen: None,
    })
    .ok();
    error
}

/// The mark of a run that was let through as the test of a refusal of
/// the runtime (C149(1)), or that tested sources that were untried
/// (C150(3)), that no source of liveness saw, and that its kind stopped:
/// as [`STARTED_REFUSED`], nothing of it runs and nothing of it was
/// removed; but the run was the kind's test, so it uses no attempt and
/// waits again once what it made is removed.
const TEST_REFUSED: &str = "started_refused_test";

/// Marks `error` as the answer of a run that was the test of a refusal of
/// the runtime, was not seen, and that the kind stopped.
pub fn mark_test_refused(mut error: CodedError, backend: &str) -> CodedError {
    error.internal = serde_json::to_value(Detail {
        backend_error: TEST_REFUSED.to_owned(),
        backend: Some(backend.to_owned()),
        chosen: None,
    })
    .ok();
    error
}

/// Whether `error` is the answer of a run that started, whose runtime its
/// kind then refused, and that the kind stopped
/// ([`mark_started_refused`], [`mark_test_refused`]).
pub fn started_and_refused(error: &CodedError) -> bool {
    matches!(
        backend_error(error).as_deref(),
        Some(STARTED_REFUSED | TEST_REFUSED)
    )
}

/// Whether `error` is the answer of a run that was the test of a refusal
/// of the runtime and was stopped unseen ([`mark_test_refused`]).
pub fn test_start_refused(error: &CodedError) -> bool {
    backend_error(error).as_deref() == Some(TEST_REFUSED)
}

/// `error` without a mark: what the caller is told when the kind could
/// not do what the mark would say.
pub(crate) fn unmarked(mut error: CodedError) -> CodedError {
    error.internal = None;
    error
}

/// The error of an operation that this backend cannot do as it is set up,
/// with the reason and what to change: a kind whose part on the host is of
/// an earlier release, for one (the `systemd` kind with an older
/// `openseat-helper` does not move spaces). It counts as an operation the
/// kind does not implement.
pub fn unsupported_here(message: impl Into<String>) -> CodedError {
    Error::Unsupported.coded(message.into())
}

/// The error of an operation that found what it works on busy with
/// another request (`what`), with the kind's own words: asking again
/// later can succeed ([`Error::retryable`]).
pub fn busy(what: impl Into<String>, message: impl Into<String>) -> CodedError {
    Error::Busy(what.into()).coded(message.into())
}

/// What is busy when a run's start could not yet remove what an earlier
/// start of the same run left (C150(1)).
pub const EARLIER_TRY: &str = "what an earlier start of the run left";

/// Whether `error` is a run's start answered busy because what an
/// earlier start of the run left cannot be removed yet. Nothing was
/// made; a run so answered for the Hub's whole busy time waits again and
/// is not lost (C151(5)).
pub fn busy_with_earlier_try(error: &CodedError) -> bool {
    matches!(Error::of(error), Some(Error::Busy(what)) if what == EARLIER_TRY)
}

/// The error of an operation of a move that a rule of the kind refused
/// before this call changed anything (`what` names what was refused), with
/// the kind's own words. A kind answers it only when nothing was changed:
/// the frame of a move then goes on past it (C119).
pub fn refused(what: impl Into<String>, message: impl Into<String>) -> CodedError {
    Error::Refused(what.into()).coded(message.into())
}

/// The error of an operation of a move that found nothing to work on and
/// changed nothing (`what` names what was looked for).
pub fn not_found(what: impl Into<String>, message: impl Into<String>) -> CodedError {
    Error::NotFound(what.into()).coded(message.into())
}

/// The error of a call on a volume that the backend does not have, with
/// the kind's own words: `volume.not_found`, marked as [`not_found`] is.
pub fn unknown_volume(message: impl Into<String>) -> CodedError {
    let message = message.into();
    let mut error = CodedError::new(ErrorCode::VolumeNotFound, message.clone());
    error.internal = not_found("the volume", message).internal;
    error
}

/// The error of an operation the kind does not implement.
pub fn unsupported(operation: &str) -> CodedError {
    Error::Unsupported.coded(format!(
        "this backend cannot `{operation}`; only kinds that move spaces can"
    ))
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
            Error::Busy("the space `s`".into()),
            Error::Refused("the space's data".into()),
            Error::NotFound("the space's data".into()),
        ] {
            let coded = CodedError::from(error.clone());
            assert_eq!(coded.code, error.code());
            assert_eq!(Error::of(&coded), Some(error));
        }
        // A refusal by a rule and a thing not found changed nothing, and
        // are final; a client sees the code it saw before (C119).
        for (coded, read) in [
            (
                refused("the space's data", "a unit of the space's user runs"),
                Error::Refused("the space's data".into()),
            ),
            (
                not_found("the space's data", "nothing to hand over"),
                Error::NotFound("the space's data".into()),
            ),
        ] {
            assert_eq!(Error::of(&coded), Some(read.clone()));
            assert!(!read.retryable());
            assert_eq!(coded.code, ErrorCode::InstanceLost);
            assert!(coded.detail.is_none());
            assert!(!refused_before_start(&coded));
        }
        // Busy is asked again; a refusal by a rule is final (C117(4)).
        let busy = busy("the space `s`", "another request moves it");
        assert_eq!(Error::of(&busy), Some(Error::Busy("the space `s`".into())));
        assert!(Error::of(&busy).unwrap().retryable());
        assert_eq!(busy.code, ErrorCode::DeployInProgress);
        assert_eq!(
            Error::of(&unsupported("take_space")),
            Some(Error::Unsupported)
        );
        let here = unsupported_here("upgrade openseat-helper");
        assert_eq!(Error::of(&here), Some(Error::Unsupported));
        assert_eq!(here.message, "upgrade openseat-helper");
        // Only a stopped or missing backend may answer otherwise later. A
        // run recorded on no backend does not carry the code the runner
        // asks again for without end.
        assert!(Error::Stopped("a".into()).retryable());
        assert!(Error::Missing("a".into()).retryable());
        let unassigned = Error::Unassigned("the run `r`".into());
        assert!(!unassigned.retryable());
        assert_ne!(unassigned.code(), ErrorCode::IsolationProtectionMissing);
        assert_ne!(unassigned.code(), ErrorCode::RunLost);
        assert_eq!(
            CodedError::from(Error::Stopped("a".into())).code,
            ErrorCode::BackendStopped
        );
        assert_eq!(
            CodedError::from(Error::Missing("a".into())).code,
            ErrorCode::BackendMissing
        );
        let other = CodedError::new(ErrorCode::InstanceLost, "gone").with_detail(["x"]);
        assert_eq!(Error::of(&other), None);
        assert_eq!(
            Error::of(&CodedError::new(ErrorCode::InstanceLost, "gone")),
            None
        );
    }

    #[test]
    fn a_client_sees_the_backends_name_and_nothing_that_marks_the_error() {
        for error in [
            Error::Unsupported,
            Error::Stopped("b".into()),
            Error::Missing("b".into()),
            Error::Unassigned("the run `r`".into()),
            Error::Mismatch {
                recorded: "a".into(),
                chosen: "b".into(),
            },
        ] {
            let coded = CodedError::from(error.clone());
            let sent = serde_json::to_string(&coded).unwrap();
            assert!(!sent.contains(DETAIL_KEY), "{sent}");
            // What a client sends back, or what is read from anywhere
            // else, is never one of these.
            let read: CodedError = serde_json::from_str(&sent).unwrap();
            assert_eq!(Error::of(&read), None);
        }
        let shown = CodedError::from(Error::Stopped("b".into()));
        assert_eq!(shown.detail, Some(serde_json::json!({ "backend": "b" })));
        // A detail written to look like the mark is not believed either.
        let forged = CodedError::new(ErrorCode::InstanceLost, "x")
            .with_detail(serde_json::json!({ DETAIL_KEY: "stopped", "backend": "b" }));
        assert_eq!(Error::of(&forged), None);
    }
}
