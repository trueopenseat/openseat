//! The storage conformance suite: the contract every database
//! implementation keeps. An implementation's test calls [`run`] with a way
//! to open a fresh, empty store.
//!
//! Failures are panics, as in any test.

pub mod concurrency;
pub mod crud;

use crate::model::{ServerRole, Space, SpaceKind, User};
use crate::repo::Store;
use openseat_types::id::{SpaceId, UserId};
use openseat_types::project::Visibility;
use openseat_types::settings::SpaceSettings;
use std::future::Future;

/// Runs every case, each on a store of its own.
pub async fn run<S, F, Fut>(open: F)
where
    S: Store + Clone + 'static,
    F: Fn() -> Fut,
    Fut: Future<Output = S>,
{
    crud::users(&open().await).await;
    crud::spaces(&open().await).await;
    crud::leases(&open().await).await;
    crud::events(&open().await).await;
    concurrency::one_lease_two_holders(&open().await).await;
    concurrency::one_row_two_writers(&open().await).await;
    concurrency::a_retry_after_a_conflict_succeeds(&open().await).await;
    concurrency::a_write_repeated_after_an_unknown_outcome(&open().await).await;
}

pub(crate) const T0: i64 = 1_800_000_000_000;

pub(crate) fn user(name: &str) -> User {
    User {
        id: UserId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        name: name.to_owned(),
        email: None,
        role: ServerRole::Publisher,
        password_hash: "$argon2id$not-a-real-hash".to_owned(),
        must_change_password: false,
        otp_expires_at: None,
        disabled: false,
    }
}

pub(crate) fn space(name: &str, owner: &User) -> Space {
    Space {
        id: SpaceId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        name: name.parse().expect("a valid space name"),
        content_type: "fastapi".to_owned(),
        kind: SpaceKind::Service,
        title: None,
        owner_id: owner.id,
        visibility: Visibility::Private,
        settings: SpaceSettings::default(),
        active_version_id: None,
        secrets_revision: 0,
        node_id: "node-1".to_owned(),
    }
}
