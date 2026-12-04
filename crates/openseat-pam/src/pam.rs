//! The PAM call, through `nonstick` (C11): `pam_start` with the service
//! and the user name, `PAM_RHOST`, `pam_authenticate`, then
//! `pam_acct_mgmt`. Any result but success from either refuses, a
//! password that must be changed included. No session is opened and no
//! credential is set.
//!
//! The conversation answers the first prompt for hidden input with the
//! password and fails every other prompt. Error and information messages
//! are discarded: they may say why an account was refused, which the Hub
//! is never told.
//!
//! Both calls are made with `PAM_DISALLOW_NULL_AUTHTOK`, so that a stack
//! with `nullok` (the include variant of the documentation) still refuses
//! an account without a password.
//!
//! Memory: the password stays in the caller's buffer, which is wiped. To
//! answer the prompt `nonstick` takes it as an `OsString`, copies it into
//! memory that libpam frees at `pam_end` (Linux-PAM overwrites its copy of
//! the item there), and drops that `OsString` without wiping it: one
//! short-lived copy this program cannot reach.

use nonstick::conv::Exchange;
use nonstick::items::{Items, ItemsMut};
use nonstick::{AuthnFlags, Conversation, ErrorCode, PamShared, Transaction, TransactionBuilder};
use std::cell::Cell;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;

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
    fn check(&self, service: &str, user: &str, password: &[u8], rhost: &str) -> PamResult;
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
        let second = MaskedQAndA::new(OsStr::new("Code: "));
        let error = ErrorMsg::new(OsStr::new("Your account has expired"));
        let info = InfoMsg::new(OsStr::new("Last login"));
        answerer.communicate(&[
            error.exchange(),
            first.exchange(),
            visible.exchange(),
            second.exchange(),
            info.exchange(),
        ]);
        assert_eq!(first.answer().unwrap(), OsString::from("secret"));
        assert_eq!(visible.answer(), Err(ErrorCode::ConversationError));
        assert_eq!(second.answer(), Err(ErrorCode::ConversationError));
        assert_eq!(error.answer(), Ok(()));
        assert_eq!(info.answer(), Ok(()));
        // A later call gets no password either.
        let again = MaskedQAndA::new(OsStr::new("Password: "));
        answerer.communicate(&[again.exchange()]);
        assert_eq!(again.answer(), Err(ErrorCode::ConversationError));
    }
}
