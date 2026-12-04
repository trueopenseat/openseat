//! The PAM call, through `nonstick` (C11): `pam_start` with the service
//! and the user name, `PAM_RHOST`, `pam_authenticate`, then
//! `pam_acct_mgmt`. Any result but success from either refuses, a
//! password that must be changed included. No session is opened and no
//! credential is set.
//!
//! The conversation answers the first prompt for hidden input with the
//! password and fails every other prompt. A batch of messages that holds
//! more than one prompt for hidden input is failed whole, before any
//! answer is filled, so that no copy of the password is made for it.
//! Error and information messages are discarded: they may say why an
//! account was refused, which the Hub is never told.
//!
//! Before `pam_start`, the service's file must be a regular file under
//! `/etc/pam.d`, owned by root and writable by nobody else, opened without
//! following a link (`check_service_file`). Linux-PAM would otherwise use
//! `/etc/pam.d/other` for a missing service, which may admit anyone.
//!
//! Both calls are made with `PAM_DISALLOW_NULL_AUTHTOK`, so that a stack
//! with `nullok` (the include variant of the documentation) still refuses
//! an account without a password.
//!
//! Memory: the password stays in the caller's buffer, which is wiped. To
//! answer the one prompt `nonstick` takes it as an `OsString`, copies it
//! into memory that libpam frees at `pam_end` (Linux-PAM overwrites its
//! copy of the item there), and drops that `OsString` without wiping it:
//! one short-lived copy this program cannot reach. A module that keeps the
//! answer elsewhere, or copies it, is beyond this program too.

use nonstick::conv::Exchange;
use nonstick::items::{Items, ItemsMut};
use nonstick::{AuthnFlags, Conversation, ErrorCode, PamShared, Transaction, TransactionBuilder};
use rustix::fs::{FileType, Mode, OFlags};
use std::cell::Cell;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Where Linux-PAM reads a service's file.
pub const PAM_DIR: &str = "/etc/pam.d";

/// What PAM said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PamResult {
    /// Both calls succeeded. The user name PAM holds at the end, which a
    /// module may have changed.
    Success { user: Option<String> },
    /// A call failed: which, and the name of its code.
    Failure { step: &'static str, code: String },
}

/// The PAM call. `LinuxPam` is the real one; the program's tests put a
/// fake in its place, so that they run without PAM and without root.
pub trait Pam {
    /// Whether PAM can be asked with this service at all. Checked before
    /// the request is read: an error closes the connection without an
    /// answer, and the Hub reports the program unavailable.
    fn ready(&self, service: &str) -> Result<(), String>;
    fn check(&self, service: &str, user: &str, password: &[u8], rhost: &str) -> PamResult;
}

/// The service's file `<dir>/<service>` and `dir` itself must belong to
/// `owner` (root, except in tests) and be writable by nobody else. Neither
/// is followed if it is a link. `service` is a name the configuration
/// checked: no `/`, not `.` or `..`.
pub fn check_service_file(dir: &Path, service: &str, owner: u32) -> Result<(), String> {
    let shown = dir.join(service);
    let shown = shown.display();
    let dir_fd = rustix::fs::open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| {
        format!(
            "cannot open `{}` (a link is not followed): {e}",
            dir.display()
        )
    })?;
    let stat = rustix::fs::fstat(&dir_fd)
        .map_err(|e| format!("cannot look at `{}`: {e}", dir.display()))?;
    crate::config::owned_safely(stat.st_uid, stat.st_mode, owner)
        .map_err(|why| format!("`{}` {why}", dir.display()))?;
    // Non-blocking, so that a FIFO in its place cannot hold the program.
    let fd = rustix::fs::openat(
        &dir_fd,
        service,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|e| {
        format!(
            "cannot open the PAM service's file `{shown}` (a link is not followed): {e}; \
             without it Linux-PAM would use /etc/pam.d/other"
        )
    })?;
    let stat = rustix::fs::fstat(&fd).map_err(|e| format!("cannot look at `{shown}`: {e}"))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(format!(
            "the PAM service's file `{shown}` is not a regular file"
        ));
    }
    crate::config::owned_safely(stat.st_uid, stat.st_mode, owner)
        .map_err(|why| format!("the PAM service's file `{shown}` {why}"))
}

/// PAM through the host's libpam.
#[derive(Clone, Copy, Debug, Default)]
pub struct LinuxPam;

/// Answers the first hidden prompt with the password, and nothing else.
struct Answerer<'a> {
    password: &'a [u8],
    answered: Cell<bool>,
}

impl Conversation for Answerer<'_> {
    fn communicate(&self, messages: &[Exchange]) {
        let hidden = messages
            .iter()
            .filter(|m| matches!(m, Exchange::MaskedPrompt(_)))
            .count();
        if hidden > 1 {
            // Failed whole, before any answer is filled; and no later
            // batch gets the password either.
            self.answered.set(true);
            for message in messages {
                message.set_error(ErrorCode::ConversationError);
            }
            return;
        }
        for message in messages {
            match message {
                Exchange::MaskedPrompt(prompt) if !self.answered.get() => {
                    self.answered.set(true);
                    prompt.set_answer(Ok(OsString::from(OsStr::from_bytes(self.password))));
                }
                // Never passed on, never logged.
                Exchange::Error(m) => m.set_answer(Ok(())),
                Exchange::Info(m) => m.set_answer(Ok(())),
                other => other.set_error(ErrorCode::ConversationError),
            }
        }
    }
}

fn code_name(code: ErrorCode) -> String {
    format!("{code:?}")
}

impl Pam for LinuxPam {
    fn ready(&self, service: &str) -> Result<(), String> {
        check_service_file(Path::new(PAM_DIR), service, 0)
    }

    fn check(&self, service: &str, user: &str, password: &[u8], rhost: &str) -> PamResult {
        let answerer = Answerer {
            password,
            answered: Cell::new(false),
        };
        let mut transaction = match TransactionBuilder::new_with_service(service)
            .username(user)
            .build(answerer)
        {
            Ok(transaction) => transaction,
            Err(code) => {
                return PamResult::Failure {
                    step: "pam_start",
                    code: code_name(code),
                };
            }
        };
        if let Err(code) = transaction
            .items_mut()
            .set_remote_host(Some(OsStr::new(rhost)))
        {
            return PamResult::Failure {
                step: "pam_set_item",
                code: code_name(code),
            };
        }
        if let Err(code) = transaction.authenticate(AuthnFlags::DISALLOW_NULL_AUTHTOK) {
            return PamResult::Failure {
                step: "pam_authenticate",
                code: code_name(code),
            };
        }
        if let Err(code) = transaction.account_management(AuthnFlags::DISALLOW_NULL_AUTHTOK) {
            return PamResult::Failure {
                step: "pam_acct_mgmt",
                code: code_name(code),
            };
        }
        let user = match transaction.items().user() {
            Ok(user) => user.and_then(|u| u.into_string().ok()),
            Err(code) => {
                return PamResult::Failure {
                    step: "pam_get_item",
                    code: code_name(code),
                };
            }
        };
        PamResult::Success { user }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nonstick::conv::{ErrorMsg, InfoMsg, MaskedQAndA, QAndA};

    #[test]
    fn only_the_first_hidden_prompt_gets_the_password() {
        let answerer = Answerer {
            password: b"secret",
            answered: Cell::new(false),
        };
        let first = MaskedQAndA::new(OsStr::new("Password: "));
        let visible = QAndA::new(OsStr::new("login: "));
        let error = ErrorMsg::new(OsStr::new("Your account has expired"));
        let info = InfoMsg::new(OsStr::new("Last login"));
        answerer.communicate(&[
            error.exchange(),
            first.exchange(),
            visible.exchange(),
            info.exchange(),
        ]);
        assert_eq!(first.answer().unwrap(), OsString::from("secret"));
        assert_eq!(visible.answer(), Err(ErrorCode::ConversationError));
        assert_eq!(error.answer(), Ok(()));
        assert_eq!(info.answer(), Ok(()));
        // A later call gets no password.
        let again = MaskedQAndA::new(OsStr::new("Password: "));
        answerer.communicate(&[again.exchange()]);
        assert_eq!(again.answer(), Err(ErrorCode::ConversationError));
    }

    #[test]
    fn a_batch_with_two_hidden_prompts_is_failed_whole() {
        let answerer = Answerer {
            password: b"secret",
            answered: Cell::new(false),
        };
        let first = MaskedQAndA::new(OsStr::new("Password: "));
        let second = MaskedQAndA::new(OsStr::new("Code: "));
        let info = InfoMsg::new(OsStr::new("Hello"));
        answerer.communicate(&[info.exchange(), first.exchange(), second.exchange()]);
        assert_eq!(first.answer(), Err(ErrorCode::ConversationError));
        assert_eq!(second.answer(), Err(ErrorCode::ConversationError));
        assert_eq!(info.answer(), Err(ErrorCode::ConversationError));
        // Nor does a later batch get it.
        let later = MaskedQAndA::new(OsStr::new("Password: "));
        answerer.communicate(&[later.exchange()]);
        assert_eq!(later.answer(), Err(ErrorCode::ConversationError));
    }

    #[test]
    fn the_service_file_must_be_the_owners_regular_file_writable_by_nobody_else() {
        use std::os::unix::fs::PermissionsExt;
        let me = rustix::process::getuid().as_raw();
        let mode = |path: &Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let dir = tempfile::tempdir().unwrap();
        mode(dir.path(), 0o755);
        let file = dir.path().join("openseat");
        std::fs::write(&file, "auth required pam_unix.so\n").unwrap();
        mode(&file, 0o644);
        check_service_file(dir.path(), "openseat", me).unwrap();
        // Missing: Linux-PAM would use `other`.
        let why = check_service_file(dir.path(), "missing", me).unwrap_err();
        assert!(why.contains("other"), "{why}");
        // Another owner.
        assert!(check_service_file(dir.path(), "openseat", me.wrapping_add(1)).is_err());
        // Writable by the group, by others.
        for writable in [0o664, 0o646] {
            mode(&file, writable);
            let why = check_service_file(dir.path(), "openseat", me).unwrap_err();
            assert!(why.contains("nobody but its owner"), "{why}");
        }
        mode(&file, 0o644);
        // A link is not followed.
        std::os::unix::fs::symlink(&file, dir.path().join("link")).unwrap();
        assert!(check_service_file(dir.path(), "link", me).is_err());
        // A directory is not a file.
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        mode(&dir.path().join("sub"), 0o755);
        assert!(check_service_file(dir.path(), "sub", me).is_err());
        // A FIFO is not a file, and does not hold the check.
        rustix::fs::mkfifoat(rustix::fs::CWD, dir.path().join("fifo"), Mode::from(0o644)).unwrap();
        assert!(check_service_file(dir.path(), "fifo", me).is_err());
        // A directory others may write.
        mode(dir.path(), 0o777);
        assert!(check_service_file(dir.path(), "openseat", me).is_err());
        mode(dir.path(), 0o755);
        // A directory that is a link.
        let linked = tempfile::tempdir().unwrap();
        let link = linked.path().join("pam.d");
        std::os::unix::fs::symlink(dir.path(), &link).unwrap();
        assert!(check_service_file(&link, "openseat", me).is_err());
    }
}
