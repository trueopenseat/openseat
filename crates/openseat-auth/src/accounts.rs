//! From a provider's identity to an account: the look-up by provider id
//! and subject, the creation of accounts at first sign-in, the user-name
//! rule, the replacement of a provider's groups, the check of the recorded
//! issuer, and the linking of identities by an administrator.

use crate::admin::{not_found, require};
use crate::device::Approved;
use crate::flow::{Flow, Reauthentication};
use crate::permissions::Act;
use crate::provider::{
    External, ExternalIdentity, LOCAL_PROVIDER, MAX_SUBJECT_BYTES, ProviderStatus,
};
use crate::session::SignIn;
use crate::{Auth, Principal, db};
use openseat_store::model::{Group, Identity, IdentityId, Millis, ServerRole, User};
use openseat_store::repo::{Store, StoreError};
use openseat_types::config::{CreateAccounts, ProviderConfig, ProviderKind};
use openseat_types::event::Event;
use openseat_types::id::{GroupId, UserId};
use openseat_types::permissions::Perm;
use openseat_types::{Error, ErrorCode, Result};
use serde_json::json;
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::Arc;

/// The longest user name.
const MAX_NAME_CHARS: usize = 64;
/// The longest email address taken from a provider.
const MAX_EMAIL_BYTES: usize = 254;

/// Where to send the browser, and the cookie to set on the way.
#[derive(Clone, PartialEq, Eq)]
pub struct ProviderStart {
    /// The address at the provider.
    pub redirect: String,
    /// The cookie that binds the answer to this browser.
    pub cookie: StartCookie,
}

/// The cookie a start of a sign-in sets; set with
/// [`crate::session::Cookies::start`].
#[derive(Clone, PartialEq, Eq)]
pub enum StartCookie {
    /// The sealed flow of an `oidc` or `oauth2` provider
    /// ([`crate::session::CookieKind::Flow`]).
    Flow(String),
    /// The nonce of a waiting SAML sign-in, in the cookie named after its
    /// key ([`crate::session::Cookies::set_saml`]).
    Saml { key: String, nonce: String },
}

// Both carry the `state`, or the nonce.
impl std::fmt::Debug for ProviderStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderStart").finish_non_exhaustive()
    }
}

/// What arrived at `/auth/callback/<id>`.
#[derive(Clone, Copy, Debug)]
pub struct Callback<'a> {
    /// The id in the path.
    pub provider_id: &'a str,
    /// The value of the flow cookie, if the browser sent one.
    pub flow_cookie: Option<&'a str>,
    pub state: Option<&'a str>,
    pub code: Option<&'a str>,
    /// The `error` the provider reported, if any.
    pub error: Option<&'a str>,
    /// The value of the session cookie, if the browser is signed in.
    pub session: Option<&'a str>,
    pub client_addr: IpAddr,
}

/// One client address may start this many sign-ins at a provider within
/// [`START_WINDOW`].
///
/// Many people can share one address, behind an office's or a campus's
/// gateway, and a class that opens the Hub at the same minute starts a
/// sign-in each, some of them twice. 300 a minute, five a second, serves
/// some hundreds of people behind one address. It can be this high
/// because a start is cheap: the Hub seals one cookie, and the provider
/// is asked for its configuration once in five seconds at most, however
/// many starts there are ([`crate::oidc::DISCOVERY_FRESH`]). What is left
/// for the limit to do is to keep one address from occupying the Hub
/// with starts.
pub const STARTS_PER_WINDOW: u32 = 300;
pub const START_WINDOW: Millis = crate::MINUTE;

/// How a callback ended.
#[derive(Clone, Debug, PartialEq, Eq)]
// One value exists per callback, and it is taken apart at once.
#[allow(clippy::large_enum_variant)]
pub enum CallbackOutcome {
    /// A new sign-in session.
    SignedIn {
        sign_in: SignIn,
        /// Where the browser was going. The hub checks it again.
        return_to: String,
    },
    /// The person signed in again, and with that approved a device code
    /// that asked for the `admin` scope.
    DeviceApproved(Approved),
    /// The person signed in again at the provider for one review (D3a4).
    /// Nothing of the session or of any token changed (DB-5): the proof is
    /// the review's. The browser goes back to the review's page.
    ReviewProved { review: String },
    /// The person signed in again at the provider for the dashboard's reads
    /// of an administrator (D4a). The proof is on the session they are in
    /// (C7); the browser goes on to `return_to`.
    DashboardProved { return_to: String },
}

/// The user name of an account created from a provider's value: lower
/// case, every character outside letters, digits and `._-` replaced by
/// `-`, cut to 64 characters. `None` when nothing usable remains.
pub fn account_name(claim: &str) -> Option<String> {
    let name: String = claim
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .take(MAX_NAME_CHARS)
        .collect();
    // The rule of every user name: it starts with a letter or digit.
    crate::admin::check_account_name(&name).ok().map(|()| name)
}

fn linked_elsewhere() -> Error {
    Error::new(
        ErrorCode::ConflictNameTaken,
        "This identity is linked to an account already. Unlink it there first: one identity \
         signs in as one account.",
    )
}

impl<S: Store + Clone + 'static> Auth<S> {
    /// The configured providers, in the order of the configuration.
    pub fn providers(&self) -> Vec<ProviderStatus> {
        self.inner.providers.iter().map(|p| p.status()).collect()
    }

    pub(crate) fn provider(&self, id: &str) -> Result<&Arc<External>> {
        self.inner
            .providers
            .iter()
            .find(|p| p.id() == id)
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::RequestNotFound,
                    "This Hub has no sign-in provider with that id.",
                )
            })
    }

    /// Compares each provider with what the database holds: the recorded
    /// issuer, and the groups its `group_map` names, which are created if
    /// absent. A provider that does not fit is not used until the
    /// configuration is corrected and the Hub restarted. The hub calls it
    /// at start; the answer says what `openseat-hub check` reports.
    pub async fn prepare_providers(&self) -> Result<Vec<ProviderStatus>> {
        for provider in &self.inner.providers {
            let fault = self.provider_fault(provider).await?;
            provider.set_fault(fault);
        }
        Ok(self.providers())
    }

    async fn provider_fault(&self, provider: &External) -> Result<Option<String>> {
        let store = &self.inner.store;
        // A SAML provider whose metadata cannot be read is faulty already.
        let Some(configured) = provider.recorded_issuer() else {
            return Ok(None);
        };
        if let Some(record) = store.provider_record(provider.id()).await.map_err(db)?
            && record.issuer != configured
        {
            return Ok(Some(issuer_changed(
                provider.id(),
                &record.issuer,
                &configured,
            )));
        }
        Ok(self.provider_groups(provider).await?.err())
    }

    /// The Hub groups of a provider's `group_map`, by name, created where
    /// absent. `Err` says which name belongs to someone else.
    async fn provider_groups(
        &self,
        provider: &External,
    ) -> Result<std::result::Result<BTreeMap<String, GroupId>, String>> {
        let store = &self.inner.store;
        let mut groups = BTreeMap::new();
        for name in provider.config.group_map.values() {
            if groups.contains_key(name) {
                continue;
            }
            let mut found = store.group_by_name(name).await.map_err(db)?;
            if found.is_none() {
                let now = self.now();
                let group = Group {
                    id: GroupId::new(),
                    created_at: now,
                    updated_at: now,
                    revision: 1,
                    name: name.clone(),
                    source: provider.id().to_owned(),
                };
                match store.insert_group(&group).await {
                    Ok(()) => {
                        self.record(
                            Event::new("group.created", now)
                                .detail(json!({ "group": group.name, "provider": provider.id() })),
                        );
                        found = Some(group);
                    }
                    // Someone else created it at the same moment.
                    Err(StoreError::NameTaken) => {
                        found = store.group_by_name(name).await.map_err(db)?;
                    }
                    Err(other) => return Err(db(other)),
                }
            }
            match found {
                Some(group) if group.source == provider.id() => {
                    groups.insert(name.clone(), group.id);
                }
                Some(group) => return Ok(Err(group_of_another_source(&group))),
                None => return Err(crate::internal("a group vanished while it was created")),
            }
        }
        Ok(Ok(groups))
    }

    fn redirect_uri(&self, provider: &External) -> String {
        format!(
            "{}/auth/callback/{}",
            self.inner.config.hub_origin,
            provider.id()
        )
    }

    async fn start_flow(
        &self,
        provider: &External,
        return_to: &str,
        reauth: Option<Reauthentication>,
        fresh: bool,
        client_addr: IpAddr,
    ) -> Result<ProviderStart> {
        match provider.config.kind {
            // Host accounts sign in on the Hub's own page, with a form.
            ProviderKind::Pam => return Err(not_a_redirect()),
            ProviderKind::Saml => {
                provider.usable()?;
                return self
                    .start_saml(provider, return_to, reauth, fresh, client_addr)
                    .await;
            }
            ProviderKind::Oidc | ProviderKind::Oauth2 => provider.usable()?,
        }
        // Fail here, and not after the person signed in at the provider.
        provider.secret()?;
        let now = self.now();
        let sign_in_again = reauth.is_some() || fresh;
        let mut flow = Flow::new(provider.id(), return_to, reauth, now)?;
        flow.fresh = fresh;
        let redirect_uri = self.redirect_uri(provider);
        let redirect = match provider.config.kind {
            ProviderKind::Oidc => {
                provider
                    .oidc_authorize_url(&flow, &redirect_uri, sign_in_again, now)
                    .await?
            }
            ProviderKind::Oauth2 => provider.oauth2_authorize_url(&flow, &redirect_uri),
            ProviderKind::Saml => return Err(crate::internal("a SAML provider has no flow")),
            ProviderKind::Pam => return Err(not_a_redirect()),
        };
        Ok(ProviderStart {
            redirect,
            cookie: StartCookie::Flow(flow.seal(&self.inner.sealer)?),
        })
    }

    /// `GET /auth/signin/<id>`: the address at the provider and the flow
    /// cookie. `return_to` is where the browser goes afterwards; the hub
    /// has checked that it is a place the Hub may send a browser to.
    ///
    /// One client address may start [`STARTS_PER_WINDOW`] sign-ins a
    /// minute.
    pub async fn begin_provider_sign_in(
        &self,
        provider_id: &str,
        return_to: &str,
        client_addr: IpAddr,
    ) -> Result<ProviderStart> {
        let provider = Arc::clone(self.provider(provider_id)?);
        if !self
            .inner
            .starts
            .allow(client_addr, self.now(), START_WINDOW, STARTS_PER_WINDOW)
        {
            return Err(crate::local::throttled(START_WINDOW));
        }
        self.start_flow(&provider, return_to, None, false, client_addr)
            .await
    }

    /// Sends `user` to sign in again, in person, at an `oidc` or `saml`
    /// provider linked to the account, for an action that needs a recent
    /// sign-in (a token for Posit Connect's clients from the account
    /// page). The provider is asked with `prompt=login` and `max_age=0`,
    /// or `ForceAuthn`, as for the device flow's `admin` scope, and the
    /// answer is refused unless it shows a sign-in made just now. `None`
    /// when the account has no such provider: it signs in again on the
    /// sign-in page.
    pub async fn begin_fresh_sign_in(
        &self,
        user: &User,
        return_to: &str,
        client_addr: IpAddr,
    ) -> Result<Option<ProviderStart>> {
        let Some(provider) = self.reauthentication_provider(user).await? else {
            return Ok(None);
        };
        if !self
            .inner
            .starts
            .allow(client_addr, self.now(), START_WINDOW, STARTS_PER_WINDOW)
        {
            return Err(crate::local::throttled(START_WINDOW));
        }
        self.start_flow(&provider, return_to, None, true, client_addr)
            .await
            .map(Some)
    }

    /// Sends `user` to sign in again at an `oidc` or `saml` provider
    /// linked to the account, to approve the device code `device`.
    pub(crate) async fn begin_reauthentication(
        &self,
        user: &User,
        device: String,
        return_to: &str,
        client_addr: IpAddr,
    ) -> Result<ProviderStart> {
        let Some(provider) = self.reauthentication_provider(user).await? else {
            return Err(Error::new(
                ErrorCode::AuthForbidden,
                "This account has no way to sign in again that the Hub can check. Use a token \
                 made with `openseat admin tokens create`.",
            ));
        };
        let reauth = Reauthentication {
            device,
            user: user.id.to_string(),
        };
        self.start_flow(&provider, return_to, Some(reauth), false, client_addr)
            .await
    }

    /// An `oidc` or `saml` provider that the account is linked to, that
    /// can be used, and that the operator set `fresh_sign_in` on (DB-18,
    /// DB-24: the one rule of the whole Hub). Every linked provider is
    /// looked at. An `oauth2` provider cannot say when the person signed
    /// in.
    pub(crate) async fn reauthentication_provider(
        &self,
        user: &User,
    ) -> Result<Option<Arc<External>>> {
        let identities = self
            .inner
            .store
            .list_identities(user.id)
            .await
            .map_err(db)?;
        Ok(self
            .inner
            .providers
            .iter()
            .find(|p| {
                matches!(p.config.kind, ProviderKind::Oidc | ProviderKind::Saml)
                    && p.config.fresh_sign_in
                    && p.fault().is_none()
                    && identities.iter().any(|i| i.provider == p.id())
            })
            .cloned())
    }

    /// `GET /auth/callback/<id>`: checks the cookie and `state`, exchanges
    /// the code, and signs the account of the identity in. The hub clears
    /// the flow cookie whatever the outcome.
    pub async fn finish_provider_sign_in(&self, callback: Callback<'_>) -> Result<CallbackOutcome> {
        let provider = Arc::clone(self.provider(callback.provider_id)?);
        let outcome = self.finish(&provider, callback).await;
        if let Err(e) = &outcome {
            let mut event = Event::new("sign_in.provider_refused", self.now());
            event.source_addr = Some(callback.client_addr);
            event.detail = json!({
                "provider": provider.id(), "code": e.code.as_str(), "reason": e.message,
            });
            self.record(event);
        }
        outcome
    }

    async fn finish(&self, provider: &External, callback: Callback<'_>) -> Result<CallbackOutcome> {
        match provider.config.kind {
            ProviderKind::Saml => {
                return Err(provider.refused("a SAML provider answers at its own address"));
            }
            // No browser is ever sent away for a host account.
            ProviderKind::Pam => return Err(not_a_redirect()),
            ProviderKind::Oidc | ProviderKind::Oauth2 => {}
        }
        let now = self.now();
        let flow = callback
            .flow_cookie
            .and_then(|value| Flow::open(&self.inner.sealer, value, now));
        let Some(flow) = flow else {
            return Err(provider.refused(
                "this browser has no sign-in in progress, or it took longer than ten minutes",
            ));
        };
        // A callback on another provider's address.
        if flow.provider != provider.id() {
            return Err(provider.refused("the sign-in was started with another provider"));
        }
        let state = callback.state.unwrap_or("");
        if state.is_empty()
            || !openseat_secrets::token_hash_matches(
                state,
                &openseat_secrets::token_hash(&flow.state),
            )
        {
            return Err(provider.refused("the answer does not belong to this sign-in"));
        }
        if let Some(error) = callback.error {
            let error: String = error
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
                .take(64)
                .collect();
            return Err(provider.refused(format!("the provider answered `{error}`")));
        }
        let Some(code) = callback.code.filter(|c| !c.is_empty() && c.len() <= 4096) else {
            return Err(provider.refused("the provider sent no code"));
        };
        provider.usable()?;
        let redirect_uri = self.redirect_uri(provider);
        let identity = match provider.config.kind {
            ProviderKind::Oidc => {
                provider
                    .oidc_identity(code, &flow, &redirect_uri, now)
                    .await?
            }
            ProviderKind::Oauth2 => provider.oauth2_identity(code, &flow, &redirect_uri).await?,
            ProviderKind::Saml => return Err(crate::internal("a SAML provider has no code")),
            ProviderKind::Pam => return Err(not_a_redirect()),
        };
        self.check_issuer(provider).await?;
        match &flow.reauth {
            None if flow.fresh && !signed_in_just_now(identity.auth_time, now) => Err(Error::new(
                ErrorCode::AuthForbidden,
                "The provider did not sign you in again just now. Start again from the \
                     account page and sign in at the provider when asked.",
            )),
            None => {
                if flow.fresh {
                    // The proof is for the account that asked for it. If
                    // the provider signed in another one, nothing is
                    // proved and no one is signed in.
                    let asked = match callback.session {
                        Some(value) => self.live_session(value).await?.map(|(_, user)| user.id),
                        None => None,
                    };
                    let signed = self.linked_account(provider, &identity).await?;
                    if asked.is_none() || signed.map(|u| u.id) != asked {
                        return Err(Error::new(
                            ErrorCode::AuthForbidden,
                            "You signed in at the provider as someone else than the account \
                             that asked to sign in again, or you are no longer signed in here. \
                             Nothing was proved. Go back to the page, and sign in with the same \
                             account.",
                        ));
                    }
                }
                let user = self
                    .account_of(provider, &identity, callback.client_addr)
                    .await?;
                // A recent sign-in only from the forced flow (`prompt=login`
                // and `max_age=0`), as for SAML's `ForceAuthn`: without it
                // `auth_time` is the provider's word alone, and a provider
                // may give the time of its answer from its own session.
                let proved_now = flow.fresh && signed_in_just_now(identity.auth_time, now);
                let sign_in = self.create_session(user, proved_now).await?;
                let mut event = Event::new("sign_in.succeeded", self.now())
                    .actor(sign_in.user.id, Some(callback.client_addr));
                event.detail = json!({ "user": sign_in.user.name, "by": provider.id() });
                self.record(event);
                Ok(CallbackOutcome::SignedIn {
                    sign_in,
                    return_to: flow.return_to,
                })
            }
            Some(reauth) => {
                let live = match callback.session {
                    Some(value) => self.live_session(value).await?,
                    None => None,
                };
                if reauth.device.starts_with(crate::proof::DASHBOARD_PREFIX) {
                    let session = live.as_ref().map(|(session, _)| session.id);
                    let signed_in = live.map(|(_, user)| user);
                    return self
                        .prove_dashboard_after_reauthentication(
                            provider, &identity, reauth, signed_in, session,
                        )
                        .await
                        .map(|()| CallbackOutcome::DashboardProved {
                            return_to: flow.return_to.clone(),
                        });
                }
                if reauth.device.starts_with(crate::proof::REVIEW_PREFIX) {
                    let session = live.as_ref().map(|(session, _)| session.id);
                    let signed_in = live.map(|(_, user)| user);
                    return self
                        .prove_review_after_reauthentication(
                            provider, &identity, reauth, signed_in, session,
                        )
                        .await
                        .map(|review| CallbackOutcome::ReviewProved { review });
                }
                let signed_in = live.map(|(_, user)| user);
                self.approve_after_reauthentication(
                    provider,
                    &identity,
                    reauth,
                    signed_in,
                    callback.client_addr,
                )
                .await
                .map(CallbackOutcome::DeviceApproved)
            }
        }
    }

    /// Records the provider's issuer at its first use, and refuses the
    /// provider if another one is recorded under its id.
    pub(crate) async fn check_issuer(&self, provider: &External) -> Result<()> {
        let Some(configured) = provider.recorded_issuer() else {
            return Err(provider
                .usable()
                .err()
                .unwrap_or_else(|| provider.misconfigured("its metadata cannot be read")));
        };
        let record = self
            .inner
            .store
            .record_provider(provider.id(), &configured, self.now())
            .await
            .map_err(db)?;
        if record.issuer != configured {
            let why = issuer_changed(provider.id(), &record.issuer, &configured);
            provider.set_fault(Some(why.clone()));
            return Err(provider.misconfigured(why));
        }
        Ok(())
    }

    /// The account an identity signs in as, created if the provider's
    /// configuration allows, with the provider's groups set.
    pub(crate) async fn account_of(
        &self,
        provider: &External,
        identity: &ExternalIdentity,
        client_addr: IpAddr,
    ) -> Result<User> {
        let store = &self.inner.store;
        // By the provider's id and the subject, and by nothing else: an
        // email address or a name can belong to someone else tomorrow.
        let linked = store
            .identity_by_subject(provider.id(), &identity.subject)
            .await
            .map_err(db)?;
        let known = match linked {
            Some(linked) => {
                let user = store.user(linked.user_id).await.map_err(db)?;
                user.map(|user| (user, linked.id))
            }
            None => None,
        };
        let (user, by) = match known {
            Some((user, _)) if user.disabled => {
                return Err(Error::new(
                    ErrorCode::AuthAccountDisabled,
                    format!(
                        "The account `{}` is disabled. Ask an administrator to enable it.",
                        user.name
                    ),
                ));
            }
            Some(known) => known,
            None => self.create_account(provider, identity, client_addr).await?,
        };
        self.replace_groups(provider, &user, by, identity, client_addr)
            .await?;
        Ok(user)
    }

    /// The role of an account this provider makes: the role of the name its
    /// `default_role` gives. Never `admin`, and a `viewer` when no server
    /// role has the name (logged once per provider and name).
    fn created_role(&self, provider: &External) -> Result<ServerRole> {
        let name = provider.config.default_role.as_str();
        // When the roles cannot be read, no account is made: a guess could
        // give a role that is wrong.
        let found = self
            .roles()?
            .server_by_name(name)
            .map(|entry| entry.key.clone())
            // An account's role is a key the store can hold; `admin` is
            // never given this way, whatever the name was.
            .and_then(|key| ServerRole::parse(&key))
            .filter(|role| *role != ServerRole::Admin && *role != ServerRole::Unknown);
        Ok(match found {
            Some(role) => role,
            None => {
                if provider.note_default_missing(name) {
                    tracing::warn!(
                        "role.default_missing: the provider {} names the default role {:?}, \
                         which is not a server role. The account was made a viewer.",
                        provider.id(),
                        name
                    );
                }
                ServerRole::Viewer
            }
        })
    }

    async fn create_account(
        &self,
        provider: &External,
        identity: &ExternalIdentity,
        client_addr: IpAddr,
    ) -> Result<(User, IdentityId)> {
        let allowed = match &provider.config.create_accounts {
            CreateAccounts::Never => false,
            CreateAccounts::Always => true,
            CreateAccounts::Groups(allowed) => identity
                .groups
                .as_ref()
                .is_some_and(|groups| groups.iter().any(|g| allowed.contains(g))),
        };
        if !allowed {
            return Err(Error::new(
                ErrorCode::AuthNoAccount,
                format!(
                    "You signed in at `{}`, but have no account on this Hub. Ask an \
                     administrator to create one or to link your identity to an account.",
                    provider.config.name
                ),
            ));
        }
        let taken = |name: &str| {
            Error::new(
                ErrorCode::AuthUsernameTaken,
                format!(
                    "An account could not be created for you: the user name `{name}` that \
                     `{}` gives is taken or cannot be used. Ask an administrator to create an \
                     account or to link your identity to one.",
                    provider.config.name
                ),
            )
        };
        let claimed = identity.username.as_deref().unwrap_or("");
        let Some(name) = account_name(claimed) else {
            return Err(taken(claimed));
        };
        let store = &self.inner.store;
        if store.user_by_name(&name).await.map_err(db)?.is_some() {
            return Err(taken(&name));
        }
        let now = self.now();
        let role = self.created_role(provider)?;
        let email = identity
            .email
            .as_deref()
            .filter(|e| e.len() <= MAX_EMAIL_BYTES && !e.chars().any(char::is_control));
        let user = User {
            id: UserId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            name: name.clone(),
            email: email.map(str::to_owned),
            role,
            // No local password: the account signs in through the provider.
            password_hash: None,
            must_change_password: false,
            otp_expires_at: None,
            disabled: false,
            mail_off: false,
            // Mailed only when the provider says it checked the address.
            email_verified: email.is_some() && identity.email_verified,
        };
        match store.insert_user(&user).await {
            Ok(()) => {}
            Err(StoreError::NameTaken) => return Err(taken(&name)),
            Err(other) => return Err(db(other)),
        }
        let link = Identity {
            id: IdentityId::new(),
            created_at: now,
            user_id: user.id,
            provider: provider.id().to_owned(),
            subject: identity.subject.clone(),
        };
        if let Err(e) = store.insert_identity(&link).await {
            // Without its identity nobody could sign in as the account.
            let _ = store.delete_user(user.id, user.revision).await;
            return Err(match e {
                StoreError::NameTaken => linked_elsewhere(),
                other => db(other),
            });
        }
        let mut event = Event::new("user.created", now).actor(user.id, Some(client_addr));
        event.detail = json!({
            "user": user.name, "role": role.as_str(), "by": provider.id(),
            "subject": identity.subject,
        });
        self.record(event);
        Ok((user, link.id))
    }

    /// Sets the user's membership of the provider's groups to exactly what
    /// `group_map` yields. Local groups and those of other providers are
    /// not touched. `by` is the stored identity that signs in: without it,
    /// unlinked since it was read, the sign-in fails.
    async fn replace_groups(
        &self,
        provider: &External,
        user: &User,
        by: IdentityId,
        identity: &ExternalIdentity,
        client_addr: IpAddr,
    ) -> Result<()> {
        let now = self.now();
        let Some(reported) = &identity.groups else {
            // Not the same as an empty list: the provider said nothing.
            let mut event =
                Event::new("sign_in.groups_unchanged", now).actor(user.id, Some(client_addr));
            event.detail = json!({
                "user": user.name, "provider": provider.id(),
                "claim": if provider.config.kind == ProviderKind::Saml {
                    provider.config.groups_attribute.as_deref().unwrap_or_default()
                } else {
                    provider.config.groups_claim.as_str()
                },
            });
            self.record(event);
            return Ok(());
        };
        let groups = match self.provider_groups(provider).await? {
            Ok(groups) => groups,
            Err(why) => {
                // A group of another source took a name of the map since
                // the Hub started. This sign-in fails and says why. The
                // provider is not switched off: once the group is gone,
                // sign-ins work again without a restart.
                let mut event =
                    Event::new("sign_in.group_conflict", now).actor(user.id, Some(client_addr));
                event.detail = json!({
                    "user": user.name, "provider": provider.id(), "problem": why,
                });
                self.record(event);
                return Err(provider.misconfigured(why));
            }
        };
        let mut wanted: Vec<GroupId> = reported
            .iter()
            .filter_map(|value| provider.config.group_map.get(value))
            .filter_map(|name| groups.get(name).copied())
            .collect();
        wanted.sort();
        wanted.dedup();
        let store = &self.inner.store;
        let before: Vec<GroupId> = store
            .list_groups_of_user(user.id)
            .await
            .map_err(db)?
            .into_iter()
            .filter(|g| g.source == provider.id())
            .map(|g| g.id)
            .collect();
        let mut held = before.clone();
        held.sort();
        if held == wanted {
            return Ok(());
        }
        store
            .set_groups_of_user_from(user.id, provider.id(), by, &wanted, now)
            .await
            .map_err(db)?;
        // Access decided with the old groups must not be served from the
        // cache.
        self.inner.cache.invalidate_user(user.id);
        let names = |ids: &[GroupId]| -> Vec<&str> {
            groups
                .iter()
                .filter(|(_, id)| ids.contains(id))
                .map(|(name, _)| name.as_str())
                .collect()
        };
        let mut event = Event::new("user.groups_replaced", now).actor(user.id, Some(client_addr));
        event.detail = json!({
            "user": user.name, "provider": provider.id(),
            "before": names(&before), "after": names(&wanted),
        });
        self.record(event);
        Ok(())
    }

    /// The account an identity is linked to, if the account may sign in.
    pub(crate) async fn linked_account(
        &self,
        provider: &External,
        identity: &ExternalIdentity,
    ) -> Result<Option<User>> {
        let store = &self.inner.store;
        let linked = store
            .identity_by_subject(provider.id(), &identity.subject)
            .await
            .map_err(db)?;
        match linked {
            Some(linked) => Ok(store
                .user(linked.user_id)
                .await
                .map_err(db)?
                .filter(|u| !u.disabled)),
            None => Ok(None),
        }
    }

    /// The identities linked to an account, oldest first.
    pub async fn list_identities(&self, actor: &Principal, user: UserId) -> Result<Vec<Identity>> {
        require(actor, Perm::ServerUsersRead)?;
        let store = &self.inner.store;
        if store.user(user).await.map_err(db)?.is_none() {
            return Err(not_found("user"));
        }
        store.list_identities(user).await.map_err(db)
    }

    /// Links an identity of a configured provider to an account, so that
    /// whoever the provider reports under `subject` signs in as it. With
    /// `remove_password` the account's local password is removed. Whoever
    /// links must be able to give what the groups of the provider give.
    pub async fn link_identity(
        &self,
        actor: &Principal,
        user: UserId,
        provider: &str,
        subject: &str,
        remove_password: bool,
    ) -> Result<Identity> {
        require(actor, Perm::ServerUsersManage)?;
        let store = &self.inner.store;
        let Some(mut user) = store.user(user).await.map_err(db)? else {
            return Err(not_found("user"));
        };
        self.require_link_within(actor, user.id, &user.name, "user.link_identity")
            .await?;
        let configured = self.inner.providers.iter().find(|p| p.id() == provider);
        let Some(configured) = configured.filter(|p| p.id() != LOCAL_PROVIDER) else {
            let known: Vec<&str> = self.inner.providers.iter().map(|p| p.id()).collect();
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                format!(
                    "`{provider}` is not the id of a configured sign-in provider. Configured: \
                     {}.",
                    if known.is_empty() {
                        "none".to_owned()
                    } else {
                        known.join(", ")
                    }
                ),
            ));
        };
        if subject.is_empty()
            || subject.len() > MAX_SUBJECT_BYTES
            || subject.chars().any(char::is_control)
        {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                "Give the subject: the fixed identifier the provider reports for the person, \
                 of 1 to 255 characters. It is not the email address.",
            ));
        }
        let now = self.now();
        let existing = store
            .identity_by_subject(provider, subject)
            .await
            .map_err(db)?;
        let identity = match existing {
            Some(existing) if existing.user_id == user.id => existing,
            Some(_) => return Err(linked_elsewhere()),
            None => {
                self.require_provider_groups(
                    actor,
                    &configured.config,
                    user.id,
                    &user.name,
                    "user.link_identity",
                )
                .await?;
                let identity = Identity {
                    id: IdentityId::new(),
                    created_at: now,
                    user_id: user.id,
                    provider: provider.to_owned(),
                    subject: subject.to_owned(),
                };
                match store.insert_identity(&identity).await {
                    Ok(()) => identity,
                    Err(StoreError::NameTaken) => return Err(linked_elsewhere()),
                    Err(other) => return Err(db(other)),
                }
            }
        };
        let removed = remove_password && user.password_hash.is_some();
        if removed {
            user.password_hash = None;
            user.must_change_password = false;
            user.otp_expires_at = None;
            user.updated_at = now;
            store.update_user(&user).await.map_err(db)?;
            self.inner.cache.invalidate_user(user.id);
        }
        self.record(self.event_by("user.identity_linked", actor).detail(json!({
            "user": user.name, "provider": provider, "subject": subject,
            "password_removed": removed,
        })));
        Ok(identity)
    }

    /// Removes a link. With the account's last link to a provider, the
    /// account leaves that provider's groups: nobody vouches for them any
    /// more. An administrator does not lose `admin` this way by their own act
    /// (AC-19). Unlinking what is not linked succeeds.
    pub async fn unlink_identity(
        &self,
        actor: &Principal,
        user: UserId,
        identity: IdentityId,
    ) -> Result<()> {
        require(actor, Perm::ServerUsersManage)?;
        let store = &self.inner.store;
        let Some(user) = store.user(user).await.map_err(db)? else {
            return Err(not_found("user"));
        };
        self.require_target_within(
            actor,
            user.id,
            &user.name,
            Act::Identity,
            "user.unlink_identity",
        )
        .await?;
        let identities = store.list_identities(user.id).await.map_err(db)?;
        let Some(found) = identities.iter().find(|i| i.id == identity) else {
            return Ok(());
        };
        let last = !identities
            .iter()
            .any(|i| i.id != found.id && i.provider == found.provider);
        if last && actor.user.id == user.id && crate::access::holds_admin(&actor.subject()) {
            let of_provider: Vec<GroupId> = actor
                .groups
                .iter()
                .filter(|g| g.source == found.provider)
                .map(|g| g.id)
                .collect();
            if !self.admin_without(actor, &of_provider) {
                return Err(Self::lockout_error());
            }
        }
        let left = store.delete_identity(found.id).await.map_err(db)?;
        // Access decided with those groups must not be served from the
        // cache.
        self.inner.cache.invalidate_user(user.id);
        self.record(
            self.event_by("user.identity_unlinked", actor)
                .detail(json!({
                    "user": user.name, "provider": found.provider, "subject": found.subject,
                    "groups_left": left,
                })),
        );
        Ok(())
    }
}

/// A provider of host accounts has no page of its own to send a browser to.
fn not_a_redirect() -> Error {
    Error::new(
        ErrorCode::RequestNotFound,
        "Host accounts sign in with the form on the Hub's sign-in page.",
    )
}

fn group_of_another_source(group: &Group) -> String {
    if group.is_local() {
        format!(
            "its `group_map` names the group `{}`, which is a local group; a group has one \
             source. Use another name in the map, or delete the local group",
            group.name
        )
    } else {
        format!(
            "its `group_map` names the group `{}`, which belongs to the provider `{}`; a group \
             has one source",
            group.name, group.source
        )
    }
}

/// Why a provider's configuration does not fit what a database holds, if
/// it does not: the issuer recorded under its id, and the sources of the
/// groups its `group_map` names. For `openseat-hub check`, which reads the
/// database without the running Hub's help; the Hub itself finds the same
/// in [`Auth::prepare_providers`]. `configured_issuer` is what the
/// configuration gives now: [`ProviderConfig::recorded_issuer`], or for a
/// `saml` provider the entity id of its metadata, `None` when that cannot
/// be read.
pub fn conflict_with_database(
    config: &ProviderConfig,
    configured_issuer: Option<&str>,
    recorded_issuer: Option<&str>,
    groups: &[Group],
) -> Option<String> {
    if let Some(recorded) = recorded_issuer
        && let Some(configured) = configured_issuer
        && recorded != configured
    {
        return Some(issuer_changed(&config.id, recorded, configured));
    }
    config.group_map.values().find_map(|name| {
        groups
            .iter()
            .find(|g| g.name == *name && g.source != config.id)
            .map(group_of_another_source)
    })
}

fn issuer_changed(id: &str, recorded: &str, configured: &str) -> String {
    format!(
        "the provider id `{id}` was first used with `{recorded}` and is now configured with \
         `{configured}`. An id is never reused for a different provider, because the accounts \
         linked under it would pass to whoever the new provider names the same. Restore the \
         address, or give the new provider a new id"
    )
}

/// A time in the database as seconds since the Unix epoch.
pub(crate) fn seconds(at: Millis) -> i64 {
    at / crate::SECOND
}

/// Whether a provider's `auth_time`, in seconds, is within
/// [`crate::device::FRESH_SIGN_IN`] of `now`. A time no clock can show is
/// not a recent one.
pub(crate) fn signed_in_just_now(auth_time: Option<i64>, now: Millis) -> bool {
    auth_time.is_some_and(|at| {
        seconds(now).checked_sub(at).is_some_and(|age| {
            (-(crate::oidc::CLOCK_LEEWAY / crate::SECOND)
                ..=crate::device::FRESH_SIGN_IN / crate::SECOND)
                .contains(&age)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::account_name;
    use crate::provider::ExternalIdentity;
    use crate::testing::{addr, hub_with_provider};
    use openseat_store::model::ServerRole;
    use openseat_store::repo::UserRepo;

    fn identity(name: &str) -> ExternalIdentity {
        ExternalIdentity {
            provider: "corp".into(),
            subject: name.into(),
            display_name: None,
            email: None,
            email_verified: false,
            username: Some(name.into()),
            groups: None,
            auth_time: None,
        }
    }

    #[tokio::test]
    async fn sign_in_gives_the_key_of_a_role_an_administrator_made() {
        use crate::NewRole;
        use openseat_types::permissions::RoleKind;
        let hub = hub_with_provider("log-auditors").await;
        let admin = hub.user("adm", ServerRole::Admin).await;
        let admin = hub.principal(&admin).await;
        let made = hub
            .auth
            .create_role(
                &admin,
                NewRole {
                    kind: RoleKind::Server,
                    name: "log-auditors".into(),
                    description: String::new(),
                    permissions: vec!["server.status.read".into()],
                    reach: None,
                    every_space: None,
                },
            )
            .await
            .unwrap();
        let provider = hub.auth.provider("corp").unwrap().clone();
        let user = hub
            .auth
            .account_of(&provider, &identity("ada"), addr("203.0.113.5"))
            .await
            .unwrap();
        assert_eq!(user.role, ServerRole::parse(&made.key).unwrap());
        let stored = hub.store.user_by_name("ada").await.unwrap().unwrap();
        assert_eq!(stored.role, user.role);
    }

    #[tokio::test]
    async fn a_new_account_is_not_made_while_the_roles_cannot_be_read() {
        let hub = hub_with_provider("publisher").await;
        let provider = hub.auth.provider("corp").unwrap().clone();
        // The roles cannot be read for longer than `access.max_stale`.
        assert!(
            !hub.auth
                .inner
                .roles
                .poll(&crate::tests::DownRoles, hub.now())
                .await
        );
        hub.clock.advance(10 * 24 * 60 * 60 * 1000);
        assert!(
            !hub.auth
                .inner
                .roles
                .poll(&crate::tests::DownRoles, hub.now())
                .await
        );
        let error = hub
            .auth
            .account_of(&provider, &identity("ada"), addr("203.0.113.5"))
            .await
            .unwrap_err();
        assert_eq!(
            error.code,
            openseat_types::ErrorCode::StorageDatabaseUnavailable
        );
        // Nothing was made, not even a viewer.
        assert!(hub.store.user_by_name("ada").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn sign_in_gives_the_default_role_by_name_and_viewer_when_it_is_missing() {
        for (default_role, expected) in [
            ("publisher", ServerRole::Publisher),
            ("viewer", ServerRole::Viewer),
            // No role of this name: a viewer, and said once.
            ("log-auditors", ServerRole::Viewer),
        ] {
            let hub = hub_with_provider(default_role).await;
            let provider = hub.auth.provider("corp").unwrap().clone();
            let user = hub
                .auth
                .account_of(&provider, &identity("ada"), addr("203.0.113.5"))
                .await
                .unwrap();
            assert_eq!(user.role, expected, "{default_role}");
            let stored = hub.store.user_by_name("ada").await.unwrap().unwrap();
            assert_eq!(stored.role, expected, "{default_role}");
            assert!(
                provider.note_default_missing("log-auditors") == (default_role != "log-auditors")
            );
            assert!(!provider.note_default_missing("log-auditors"));
        }
    }

    #[tokio::test]
    async fn an_account_made_at_sign_in_is_not_called_galaxy_something() {
        let hub = hub_with_provider("publisher").await;
        let provider = hub.auth.provider("corp").unwrap().clone();
        // The name is made from the provider's value, and a colon never
        // stays in it: `galaxy:x` signs up as `galaxy-x`.
        for (claim, name) in [("galaxy:x", "galaxy-x"), ("galaxy", "galaxy")] {
            let user = hub
                .auth
                .account_of(&provider, &identity(claim), addr("203.0.113.5"))
                .await
                .unwrap();
            assert_eq!(user.name, name, "{claim}");
        }
        assert!(hub.store.user_by_name("galaxy:x").await.unwrap().is_none());
    }

    #[test]
    fn an_account_name_is_made_from_what_the_provider_reports() {
        for (claim, name) in [
            ("ada", Some("ada")),
            ("Ada.Lovelace", Some("ada.lovelace")),
            ("  ada  ", Some("ada")),
            ("ada@example.com", Some("ada-example.com")),
            ("ada lovelace", Some("ada-lovelace")),
            ("EXAMPLE\\ada", Some("example-ada")),
            ("7of9", Some("7of9")),
            // Nothing usable: it would not start with a letter or digit.
            ("", None),
            ("   ", None),
            ("-ada", None),
            ("@ada", None),
            ("../admin", None),
        ] {
            assert_eq!(account_name(claim).as_deref(), name, "{claim:?}");
        }
        // Cut to the longest user name.
        let long = account_name(&"a".repeat(300)).unwrap();
        assert_eq!(long.len(), 64);
        // Letters outside ASCII are replaced, not kept.
        assert_eq!(account_name("jörg").as_deref(), Some("j-rg"));
    }
}
