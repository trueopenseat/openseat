//! The kind and the guard of every write method of the Postgres store:
//! the table of §1 of the design, as the contract a test checks (C37).
//!
//! A test runs each method with the recording executor and fails unless
//! the first statement of its transaction is the guard named here, and
//! fails for a write method that this table leaves out. 5.1-B2 adds the
//! methods of its repositories.

use super::{accounts, events, leases, providers, saml, sessions};

/// How a transaction keeps its decision at READ COMMITTED (§1, P8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The row decides: one statement whose condition is on the row it
    /// changes, or an insert on a unique key. No guard.
    R,
    /// The space row `FOR NO KEY UPDATE` first.
    S,
    /// Another row that owns the decision, first.
    O,
    /// A parent deleted: the parent `FOR UPDATE` first.
    P,
    /// No row owns it: advisory keys, in ascending order, first.
    K,
    /// A counter that may not exist: inserted if absent, then locked.
    C,
    /// Several rows and no decision read: atomicity only.
    N,
    /// Batches over many owners: one transaction each.
    B,
}

/// What the first statement after `BEGIN` must be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Guard {
    /// No guard: the method only has to run as itself.
    None,
    /// This statement, as written in the source.
    First(&'static str),
    /// `pg_advisory_xact_lock` on the key of this scope.
    Advisory(&'static str),
}

/// Every write method of the repositories written so far.
pub const KINDS: &[(&str, Kind, Guard)] = &[
    // accounts.rs
    (
        "insert_user",
        Kind::R,
        Guard::First(accounts::NEXT_USER_NUMBER),
    ),
    ("update_user", Kind::R, Guard::None),
    (
        "delete_user",
        Kind::P,
        Guard::First(accounts::LOCK_USER_TO_DELETE),
    ),
    ("insert_group", Kind::R, Guard::None),
    ("update_group", Kind::R, Guard::None),
    (
        "delete_group",
        Kind::P,
        Guard::First(accounts::LOCK_GROUP_TO_DELETE),
    ),
    ("add_group_member", Kind::R, Guard::None),
    ("remove_group_member", Kind::R, Guard::None),
    (
        "set_group_members",
        Kind::O,
        Guard::First(accounts::LOCK_GROUP),
    ),
    (
        "set_groups_of_user_from",
        Kind::O,
        Guard::First(accounts::LOCK_USER),
    ),
    ("insert_identity", Kind::R, Guard::None),
    ("delete_identity", Kind::R, Guard::None),
    ("insert_token", Kind::R, Guard::None),
    ("touch_token", Kind::R, Guard::None),
    ("delete_token", Kind::R, Guard::None),
    ("delete_tokens_of_user", Kind::R, Guard::None),
    ("delete_expired_tokens", Kind::R, Guard::None),
    ("put_login_attempt", Kind::R, Guard::None),
    (
        "reserve_login_attempt",
        Kind::C,
        Guard::First(accounts::PLACE_LOGIN_ATTEMPT),
    ),
    ("delete_login_attempt", Kind::R, Guard::None),
    ("delete_passed_login_attempts", Kind::R, Guard::None),
    // sessions.rs
    ("insert_session", Kind::R, Guard::None),
    ("touch_session", Kind::R, Guard::None),
    (
        "delete_session",
        Kind::P,
        Guard::First(sessions::LOCK_SESSION),
    ),
    (
        "delete_sessions_of_user",
        Kind::P,
        Guard::First(sessions::LOCK_SESSIONS_OF_USER),
    ),
    (
        "delete_expired_sessions",
        Kind::P,
        Guard::First(sessions::LOCK_EXPIRED_SESSIONS),
    ),
    ("insert_content_session", Kind::R, Guard::None),
    ("delete_content_sessions_of_space", Kind::R, Guard::None),
    ("delete_expired_content_sessions", Kind::R, Guard::None),
    ("insert_auth_code", Kind::R, Guard::None),
    (
        "use_auth_code",
        Kind::R,
        Guard::First(sessions::USE_AUTH_CODE),
    ),
    ("delete_expired_auth_codes", Kind::R, Guard::None),
    // providers.rs
    (
        "record_provider",
        Kind::R,
        Guard::First(providers::RECORD_PROVIDER),
    ),
    ("insert_device_code", Kind::R, Guard::None),
    (
        "start_device_code",
        Kind::K,
        Guard::Advisory(providers::DEVICE_CODES.0),
    ),
    (
        "decide_device_code",
        Kind::R,
        Guard::First(providers::DECIDE_DEVICE_CODE),
    ),
    (
        "poll_device_code",
        Kind::O,
        Guard::First(providers::LOCK_DEVICE_CODE),
    ),
    ("delete_expired_device_codes", Kind::R, Guard::None),
    // saml.rs
    (
        "insert_saml_request",
        Kind::K,
        Guard::Advisory(saml::SAML_REQUESTS.0),
    ),
    (
        "count_saml_refusal",
        Kind::R,
        Guard::First(saml::COUNT_REFUSAL),
    ),
    ("claim_saml_request", Kind::R, Guard::None),
    (
        "finish_saml_sign_in",
        Kind::R,
        Guard::First(saml::RECORD_ASSERTION),
    ),
    ("delete_expired_saml_rows", Kind::B, Guard::None),
    // host_accounts.rs
    (
        "reserve_login_attempts",
        Kind::C,
        Guard::First(accounts::PLACE_LOGIN_ATTEMPT),
    ),
    // leases.rs
    (
        "acquire_lease",
        Kind::R,
        Guard::First(leases::ACQUIRE_LEASE),
    ),
    (
        "release_lease",
        Kind::R,
        Guard::First(leases::RELEASE_LEASE),
    ),
    // events.rs
    (
        "insert_events",
        Kind::N,
        Guard::First(events::INSERT_EVENTS),
    ),
    ("delete_events_before", Kind::R, Guard::None),
    // environments.rs
    ("insert_environment", Kind::R, Guard::None),
    ("set_environment_state", Kind::R, Guard::None),
    ("touch_environment", Kind::R, Guard::None),
    ("delete_environment", Kind::R, Guard::None),
];

/// The kind and guard of a method; `None` for one the table leaves out.
pub fn of(method: &str) -> Option<(Kind, Guard)> {
    KINDS
        .iter()
        .find(|(name, _, _)| *name == method)
        .map(|(_, kind, guard)| (*kind, *guard))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_method_is_named_once_and_its_guard_fits_its_kind() {
        let mut names: Vec<&str> = KINDS.iter().map(|(name, _, _)| *name).collect();
        names.sort_unstable();
        let count = names.len();
        names.dedup();
        assert_eq!(names.len(), count, "a method is named twice");
        for (name, kind, guard) in KINDS {
            match kind {
                Kind::S | Kind::O | Kind::P | Kind::C => {
                    assert!(
                        matches!(guard, Guard::First(_)),
                        "{name}: {kind:?} needs a row"
                    )
                }
                Kind::K => assert!(matches!(guard, Guard::Advisory(_)), "{name}"),
                Kind::R | Kind::N | Kind::B => {
                    assert!(!matches!(guard, Guard::Advisory(_)), "{name}")
                }
            }
            if let Guard::First(text) = guard
                && matches!(kind, Kind::O | Kind::P)
            {
                assert!(text.contains(" FOR "), "{name}: {text}");
            }
        }
    }
}
