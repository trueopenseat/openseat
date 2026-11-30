//! The provider interface and account look-up.
//!
//! A provider turns a credential or a callback into an external identity.
//! The Hub then finds the account linked to that identity. Stage 1 has one
//! provider, the local password; OIDC, SAML and PAM come later and
//! implement the same trait.

use crate::{Auth, db};
use openseat_store::model::{Identity, IdentityId, Millis, User};
use openseat_store::repo::{Store, StoreResult};
use openseat_types::Result;
use openseat_types::id::UserId;
use openseat_types::ports::PortFuture;
use std::net::IpAddr;

/// The name of the local password provider.
pub const LOCAL_PROVIDER: &str = "local";

/// Who a provider says somebody is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalIdentity {
    pub provider: String,
    /// The provider's stable name for the person.
    pub subject: String,
    pub display_name: Option<String>,
    pub email: Option<String>,
    /// Group names as the provider reports them at this sign-in.
    pub groups: Vec<String>,
}

/// What a person presents to a provider.
#[derive(Clone, Copy)]
pub enum Credential<'a> {
    Password {
        username: &'a str,
        password: &'a str,
    },
    /// The query of a provider's callback request.
    Callback { query: &'a str },
}

// A password must not reach a log.
impl std::fmt::Debug for Credential<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Credential::Password { .. } => "Credential::Password(..)",
            Credential::Callback { .. } => "Credential::Callback(..)",
        })
    }
}

/// A way to sign in.
pub trait Provider: Send + Sync {
    /// The name the provider's identities are stored under.
    fn name(&self) -> &str;

    /// Checks the credential. `client_addr` is the address the request
    /// came from, for throttling.
    fn authenticate<'a>(
        &'a self,
        credential: Credential<'a>,
        client_addr: IpAddr,
    ) -> PortFuture<'a, Result<ExternalIdentity>>;
}

/// The account an identity belongs to. A local identity is the account of
/// that name; any other is looked up among the linked identities. A
/// disabled account is returned too: the caller refuses it.
pub async fn find_account<S: Store>(
    store: &S,
    identity: &ExternalIdentity,
) -> StoreResult<Option<User>> {
    if identity.provider == LOCAL_PROVIDER {
        return store.user_by_name(&identity.subject).await;
    }
    let linked = store
        .identity_by_subject(&identity.provider, &identity.subject)
        .await?;
    match linked {
        Some(linked) => store.user(linked.user_id).await,
        None => Ok(None),
    }
}

/// Links an external identity to an account.
pub async fn link_identity<S: Store>(
    store: &S,
    user: UserId,
    identity: &ExternalIdentity,
    now: Millis,
) -> StoreResult<()> {
    store
        .insert_identity(&Identity {
            id: IdentityId::new(),
            created_at: now,
            user_id: user,
            provider: identity.provider.clone(),
            subject: identity.subject.clone(),
        })
        .await
}

/// The local password provider over an [`Auth`].
pub struct LocalProvider<S> {
    auth: Auth<S>,
}

impl<S> LocalProvider<S> {
    pub fn new(auth: Auth<S>) -> Self {
        Self { auth }
    }
}

impl<S: Store + Clone + 'static> Provider for LocalProvider<S> {
    fn name(&self) -> &str {
        LOCAL_PROVIDER
    }

    fn authenticate<'a>(
        &'a self,
        credential: Credential<'a>,
        client_addr: IpAddr,
    ) -> PortFuture<'a, Result<ExternalIdentity>> {
        Box::pin(async move {
            let Credential::Password { username, password } = credential else {
                return Err(openseat_types::Error::new(
                    openseat_types::ErrorCode::RequestInvalid,
                    "Local accounts sign in with a user name and password.",
                ));
            };
            let user = self
                .auth
                .verified_user(username, password, client_addr)
                .await?;
            let groups = self
                .auth
                .inner
                .store
                .list_groups_of_user(user.id)
                .await
                .map_err(db)?;
            Ok(ExternalIdentity {
                provider: LOCAL_PROVIDER.to_owned(),
                subject: user.name.clone(),
                display_name: None,
                email: user.email,
                groups: groups.into_iter().map(|g| g.name).collect(),
            })
        })
    }
}
