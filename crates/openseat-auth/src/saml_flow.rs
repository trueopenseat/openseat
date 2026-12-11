//! Sign-in through a SAML provider (stage 3c, §1.4 to §1.7): the waiting
//! sign-ins of `saml_requests` and the browser's nonce cookie, the checks
//! before a response is read, and the one transaction that ends a sign-in.
//!
//! The response's own checks are [`crate::saml`]'s; the identity then
//! becomes an account by the rules of every provider
//! ([`Auth::account_of`]).

use crate::accounts::{CallbackOutcome, ProviderStart, StartCookie, signed_in_just_now};
use crate::flow::{FLOW_LIFE, MAX_RETURN_BYTES, Reauthentication};
use crate::limit::{client_net, client_prefix};
use crate::provider::{External, saml_addresses, saml_mapping};
use crate::saml::{Reason, Refusal, Tracker, is_relay_state};
use crate::{Auth, MINUTE, db, internal, random_value};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use openseat_store::model::{Millis, SamlCaps, SamlFinish, SamlRequest, User};
use openseat_store::repo::Store;
use openseat_types::config::ProviderKind;
use openseat_types::event::Event;
use openseat_types::{Error, ErrorCode, Result};
use serde_json::json;
use std::net::IpAddr;
use std::sync::Arc;

/// At most this many sign-ins may wait for one client address (an IPv6
/// address by its /64)...
pub const WAITING_PER_NET: u32 = 100;
/// ...this many for one wider network (a /24 of IPv4, a /48 of IPv6)...
pub const WAITING_PER_PREFIX: u32 = 200;
/// ...and this many in all. A start beyond a cap is not refused: it takes
/// the place of the oldest waiting sign-in of its address, else of its
/// network, else of the network with the most. Whoever fills the table
/// thus pushes out their own sign-ins first, not other people's.
pub const WAITING_IN_ALL: u32 = 10_000;
/// The caps above, as the store takes them.
pub const WAITING_CAPS: SamlCaps = SamlCaps {
    per_net: WAITING_PER_NET,
    per_prefix: WAITING_PER_PREFIX,
    total: WAITING_IN_ALL,
};
/// One client address may post this many responses within
/// [`POST_WINDOW`] that are refused before the browser's cookie is
/// checked: a `RelayState` that is not a key, no waiting sign-in, no
/// cookie or the wrong one. A post that passes that check is not counted
/// here but against its waiting sign-in ([`REFUSALS_PER_REQUEST`]).
pub const REFUSED_POSTS_PER_WINDOW: u32 = 120;
pub const POST_WINDOW: Millis = MINUTE;
/// A waiting sign-in is deleted after this many refused responses that
/// came with its cookie.
pub const REFUSALS_PER_REQUEST: u32 = 3;
/// At most this many responses are checked at one time, on the blocking
/// pool...
pub const CHECKS_AT_ONCE: usize = 8;
/// ...and a post waits at most this long for its turn. Then it is answered
/// `503` with a `Retry-After` of [`BUSY_RETRY_SECONDS`], and nothing is
/// counted against it.
pub const CHECK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
pub const BUSY_RETRY_SECONDS: u64 = 5;
/// At most this many `sign_in.provider_refused` events of one provider
/// within [`REFUSAL_EVENT_WINDOW`]; the others are counted in one
/// `sign_in.provider_refused_suppressed` event.
pub const REFUSAL_EVENTS_PER_WINDOW: u32 = 10;
pub const REFUSAL_EVENT_WINDOW: Millis = MINUTE;

/// What arrived at `POST /auth/saml/<id>/acs`.
#[derive(Clone, Copy)]
pub struct AcsPost<'a> {
    /// The id in the path.
    pub provider_id: &'a str,
    /// The form's `SAMLResponse` as posted: base64 of the document.
    pub saml_response: &'a [u8],
    /// The form's `RelayState`.
    pub relay_state: &'a str,
    /// The request's `Cookie` header, or empty.
    pub cookie_header: &'a str,
    /// Whether the request arrived over HTTPS. Over plain HTTP no SAML
    /// cookie is read.
    pub https: bool,
    /// The value of the session cookie, if the browser sent it. A post
    /// from the provider's site normally does not (`SameSite=Lax`).
    pub session: Option<&'a str>,
    pub client_addr: IpAddr,
}

// The response is a credential until it expires, and the cookies hold
// others.
impl std::fmt::Debug for AcsPost<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcsPost")
            .field("provider_id", &self.provider_id)
            .field("client_addr", &self.client_addr)
            .finish_non_exhaustive()
    }
}

/// Why a post did not sign anyone in.
enum Failure {
    /// A refusal of the response or of its binding to the browser: one
    /// general message, the reason for the log.
    Refused(Refusal),
    /// Anything else, with its own message: no account, a provider that
    /// is not usable, the database.
    Error(Error),
}

impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        Failure::Error(e)
    }
}

fn refused(reason: Reason, detail: &'static str) -> Failure {
    Failure::Refused(Refusal::new(reason, detail))
}

/// The reason of an error that [`Auth::finish_saml_sign_in`] gave for a
/// refused response, from the error's detail: one of a fixed list, for
/// the Hub's log and metric. `None` for any other error.
pub fn refusal_reason(error: &Error) -> Option<&str> {
    if error.code != ErrorCode::AuthProviderError {
        return None;
    }
    error.detail.as_ref()?.get("saml_reason")?.as_str()
}

/// The answer to a post that found no turn to be checked.
fn busy() -> Error {
    Error::new(
        ErrorCode::AuthProviderUnavailable,
        "The Hub is checking many sign-in responses at the moment. Wait a few seconds and \
         reload this page.",
    )
    .with_detail(json!({ "retry_after_seconds": BUSY_RETRY_SECONDS }))
}

/// 16 random bytes in base64url: the key of a waiting sign-in, and its
/// `RelayState`.
fn random_key() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| internal("no random bytes"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

impl<S: Store + Clone + 'static> Auth<S> {
    /// Whether `id` is a configured `saml` provider. The SAML addresses
    /// answer `404` for any other.
    pub fn is_saml_provider(&self, id: &str) -> bool {
        self.inner
            .providers
            .iter()
            .any(|p| p.id() == id && p.config.kind == ProviderKind::Saml)
    }

    /// The Hub's metadata for the `saml` provider `id` (§1.3): `None` for
    /// any other id. Given also when the provider is not usable, so that
    /// the operator can register the Hub while correcting it.
    pub fn saml_sp_metadata(&self, id: &str) -> Option<std::result::Result<String, String>> {
        let provider = self
            .inner
            .providers
            .iter()
            .find(|p| p.id() == id && p.config.kind == ProviderKind::Saml)?;
        let addresses = saml_addresses(&self.inner.config.hub_origin, id);
        Some(
            crate::saml::sp_metadata_xml(&addresses, &saml_mapping(&provider.config).subject)
                .map_err(|e| e.to_string()),
        )
    }

    /// Starts a sign-in at a SAML provider (§1.4): stores the waiting
    /// sign-in, and gives the address at the provider and the nonce for the
    /// cookie named after the key.
    pub(crate) async fn start_saml(
        &self,
        provider: &External,
        return_to: &str,
        reauth: Option<Reauthentication>,
        fresh: bool,
        client_addr: IpAddr,
    ) -> Result<ProviderStart> {
        let setup = Arc::clone(provider.saml_setup()?);
        let now = self.now();
        if !setup.still_valid(now) {
            let why = "its metadata is past its `validUntil`; replace the file with the \
                       provider's current metadata and restart the Hub";
            provider.set_fault(Some(why.to_owned()));
            return Err(provider.misconfigured(why));
        }
        let key = random_key()?;
        let nonce = random_value()?;
        // Asked to sign the person in again: for the `admin` scope, or for
        // an action that needs a recent sign-in.
        let force_authn = reauth.is_some() || fresh;
        let (redirect, tracker) =
            setup
                .start(force_authn, &key, now)
                .map_err(|refusal| match refusal.reason {
                    Reason::MetadataExpired => provider.misconfigured(refusal.detail),
                    _ => internal(refusal.detail),
                })?;
        let return_to = if return_to.len() > MAX_RETURN_BYTES {
            "/"
        } else {
            return_to
        };
        let (reauth_device, reauth_user) = match reauth {
            Some(r) => (Some(r.device), Some(r.user)),
            None => (None, None),
        };
        let row = SamlRequest {
            key: key.clone(),
            provider_id: provider.id().to_owned(),
            nonce_hash: openseat_secrets::token_hash(&nonce),
            request_id: tracker.request_id().to_owned(),
            tracker: tracker.bytes(),
            return_to: return_to.to_owned(),
            fresh,
            reauth_device,
            reauth_user,
            client_net: client_net(client_addr),
            client_prefix: client_prefix(client_addr),
            created_at: now,
            expires_at: now + FLOW_LIFE,
        };
        // Never refused for the caps: a start beyond one takes the place
        // of an older waiting sign-in.
        self.inner
            .store
            .insert_saml_request(&row, WAITING_CAPS)
            .await
            .map_err(db)?;
        Ok(ProviderStart {
            redirect: redirect.as_str().to_owned(),
            cookie: StartCookie::Saml { key, nonce },
        })
    }

    /// `POST /auth/saml/<id>/acs`: checks the post's binding to a waiting
    /// sign-in of this browser, the response, and signs the account of the
    /// identity in, or approves the device code the sign-in was for.
    ///
    /// A refused response gives `auth.provider_error` with a general
    /// message; its reason, from a fixed list, is in the error's detail
    /// ([`refusal_reason`]). A post refused before the browser's cookie is
    /// checked deletes nothing, so that a junk post from another site
    /// cannot cancel a sign-in in progress; one client address may make
    /// [`REFUSED_POSTS_PER_WINDOW`] such posts a minute. A waiting sign-in
    /// whose cookie came with [`REFUSALS_PER_REQUEST`] refused responses is
    /// deleted.
    pub async fn finish_saml_sign_in(&self, post: AcsPost<'_>) -> Result<CallbackOutcome> {
        let provider = Arc::clone(self.provider(post.provider_id)?);
        if provider.config.kind != ProviderKind::Saml {
            return Err(Error::new(
                ErrorCode::RequestNotFound,
                "This Hub has no SAML sign-in provider with that id.",
            ));
        }
        // An address that has spent its refusals is turned away unread,
        // unless the browser holds the cookie of the sign-in that the
        // `RelayState` names: a page of another site, which knows no key,
        // cannot make the browser send one, and so cannot keep a person's
        // own response out.
        let holds_cookie = is_relay_state(post.relay_state)
            && self
                .cookies()
                .read_saml(post.cookie_header, post.relay_state, post.https)
                .is_some();
        if !holds_cookie
            && self.inner.acs_posts.spent(
                post.client_addr,
                self.now(),
                POST_WINDOW,
                REFUSED_POSTS_PER_WINDOW,
            )
        {
            return Err(Error::new(
                ErrorCode::AuthThrottled,
                "Too many sign-in responses from your address were refused. Wait a minute and \
                 start again from the sign-in page.",
            )
            .with_detail(json!({ "retry_after_seconds": POST_WINDOW / crate::SECOND })));
        }
        match self.finish_saml(&provider, post).await {
            Ok(outcome) => Ok(outcome),
            Err(Failure::Refused(refusal)) => {
                self.saml_refused(&provider, refusal.reason.as_str(), post.client_addr);
                Err(Error::new(
                    ErrorCode::AuthProviderError,
                    format!(
                        "The sign-in through `{}` was not accepted. Start again from the \
                         sign-in page.",
                        provider.config.name
                    ),
                )
                .with_detail(json!({
                    "saml_reason": refusal.reason.as_str(), "saml_detail": refusal.detail,
                })))
            }
            Err(Failure::Error(error)) => {
                self.saml_refused(&provider, error.code.as_str(), post.client_addr);
                Err(error)
            }
        }
    }

    /// The checks before the browser's cookie: what fails here counts
    /// against the client address.
    async fn finish_saml(
        &self,
        provider: &External,
        post: AcsPost<'_>,
    ) -> std::result::Result<CallbackOutcome, Failure> {
        let now = self.now();
        let unbound = |reason: Reason, detail: &'static str| {
            self.inner.acs_posts.allow(
                post.client_addr,
                now,
                POST_WINDOW,
                REFUSED_POSTS_PER_WINDOW,
            );
            refused(reason, detail)
        };
        // Before anything is parsed: the browser's binding (§1.5).
        let key = post.relay_state;
        if !is_relay_state(key) {
            return Err(unbound(
                Reason::RelayState,
                "the RelayState is not a key of the Hub's",
            ));
        }
        let row = self.inner.store.saml_request(key).await.map_err(db)?;
        let Some(row) = row.filter(|r| r.provider_id == provider.id() && r.expires_at > now) else {
            return Err(unbound(
                Reason::NoRequest,
                "no sign-in of this provider waits with that key",
            ));
        };
        let nonce = self
            .cookies()
            .read_saml(post.cookie_header, key, post.https);
        let Some(nonce) = nonce else {
            return Err(unbound(
                Reason::Cookie,
                "the browser has no cookie of that sign-in",
            ));
        };
        if !openseat_secrets::token_hash_matches(nonce, &row.nonce_hash) {
            return Err(unbound(
                Reason::Cookie,
                "the browser's cookie is not the one of that sign-in",
            ));
        }
        // From here a refusal counts against the waiting sign-in, whose
        // cookie only this browser holds.
        let result = self.finish_bound(provider, post, row, now).await;
        if let Err(Failure::Refused(_)) = &result {
            // The refusal stands whether or not it could be counted.
            let _ = self
                .inner
                .store
                .count_saml_refusal(key, REFUSALS_PER_REQUEST)
                .await;
        }
        result
    }

    /// The checks of a post bound to a waiting sign-in of this browser,
    /// and the end of the sign-in.
    async fn finish_bound(
        &self,
        provider: &External,
        post: AcsPost<'_>,
        row: SamlRequest,
        now: Millis,
    ) -> std::result::Result<CallbackOutcome, Failure> {
        let key = post.relay_state;
        let store = &self.inner.store;
        let tracker = Tracker::from_bytes(&row.tracker)
            .filter(|t| t.request_id() == row.request_id)
            .ok_or(Failure::Refused(Refusal::new(
                Reason::Tracker,
                "the stored request cannot be read",
            )))?;
        provider.usable()?;
        let setup = Arc::clone(provider.saml_setup()?);
        // The library's work, on the blocking pool, a few at a time; a
        // panic inside it is a refusal (`library_panic`). The turn is held
        // until the work is over, even if the post is abandoned.
        let turn = tokio::time::timeout(
            CHECK_WAIT,
            Arc::clone(&self.inner.saml_checks).acquire_owned(),
        )
        .await;
        let Ok(Ok(turn)) = turn else {
            return Err(Failure::Error(busy()));
        };
        // Whether the request asked for `ForceAuthn`: only then can the
        // response show a recent sign-in.
        let forced = tracker.force_authn();
        let response = post.saml_response.to_vec();
        let assertion = tokio::task::spawn_blocking(move || {
            let _turn = turn;
            setup.consume(&response, &tracker, now)
        })
        .await
        .map_err(|_| internal("the check of the response did not finish"))?
        .map_err(Failure::Refused)?;
        self.check_issuer(provider).await?;
        // Check 11, first half: the request gives one use, whatever comes.
        // It is claimed before the account is looked up, so that of two
        // responses posted at once only one creates the account or
        // replaces its groups.
        if !store
            .claim_saml_request(key, provider.id(), now)
            .await
            .map_err(db)?
        {
            return Err(refused(
                Reason::NoRequest,
                "the sign-in was finished by another response",
            ));
        }
        let identity = &assertion.identity;
        let reauth = match (row.reauth_device, row.reauth_user) {
            (Some(device), Some(user)) => Some(Reauthentication { device, user }),
            _ => None,
        };
        let finished = |result: SamlFinish| match result {
            SamlFinish::Done => Ok(()),
            SamlFinish::Replayed => Err(refused(Reason::Replayed, "the assertion was used before")),
        };
        if let Some(reauth) = reauth {
            // Check 11, second half: the assertion is used once.
            finished(
                store
                    .finish_saml_sign_in(
                        provider.id(),
                        &assertion.assertion_id,
                        assertion.replay_until,
                        None,
                        now,
                    )
                    .await
                    .map_err(db)?,
            )?;
            let signed_in = self.approving_user(&reauth, post.session).await?;
            if reauth.device.starts_with(crate::proof::DASHBOARD_PREFIX) {
                return self
                    .prove_dashboard_after_reauthentication(
                        provider, identity, &reauth, signed_in, None,
                    )
                    .await
                    .map(|()| CallbackOutcome::DashboardProved {
                        return_to: row.return_to.clone(),
                    })
                    .map_err(Failure::Error);
            }
            if reauth.device.starts_with(crate::proof::REVIEW_PREFIX) {
                return self
                    .prove_review_after_reauthentication(
                        provider, identity, &reauth, signed_in, None,
                    )
                    .await
                    .map(|review| CallbackOutcome::ReviewProved { review })
                    .map_err(Failure::Error);
            }
            return self
                .approve_after_reauthentication(
                    provider,
                    identity,
                    &reauth,
                    signed_in,
                    post.client_addr,
                )
                .await
                .map(CallbackOutcome::DeviceApproved)
                .map_err(Failure::Error);
        }
        // A recent sign-in only from a request with `ForceAuthn`. A
        // provider may set `AuthnInstant` to the time of each response,
        // also when it answers from its own session without asking for a
        // password (Keycloak does), so without `ForceAuthn` the time
        // proves nothing. The flows that need a recent sign-in then send
        // the person through one with `ForceAuthn`, whose answer the check
        // of the response refused (`not_fresh`) unless its `AuthnInstant`
        // is recent.
        let proved_now = forced && signed_in_just_now(identity.auth_time, now);
        if row.fresh && !proved_now {
            return Err(Failure::Error(Error::new(
                ErrorCode::AuthForbidden,
                "The provider did not sign you in again just now. Start again from the account \
                 page and sign in at the provider when asked.",
            )));
        }
        let user = self
            .account_of(provider, identity, post.client_addr)
            .await?;
        let sign_in = self.new_session(user, proved_now, assertion.session_not_on_or_after)?;
        // Check 11, second half: the assertion is used once, with the
        // session in the same transaction.
        finished(
            store
                .finish_saml_sign_in(
                    provider.id(),
                    &assertion.assertion_id,
                    assertion.replay_until,
                    Some(&sign_in.session),
                    now,
                )
                .await
                .map_err(db)?,
        )?;
        self.signed_in(&sign_in).await?;
        let mut event = Event::new("sign_in.succeeded", self.now())
            .actor(sign_in.user.id, Some(post.client_addr));
        event.detail = json!({ "user": sign_in.user.name, "by": provider.id() });
        self.record(event);
        Ok(CallbackOutcome::SignedIn {
            sign_in,
            return_to: row.return_to,
        })
    }

    /// The account that approves a device code through SAML: the one the
    /// waiting sign-in names, which only this browser's nonce cookie could
    /// select. The session cookie is not needed: a post from the
    /// provider's site does not carry it (`SameSite=Lax`), and from a site
    /// of the same site it may carry one that has expired. A live session
    /// of another account in this browser refuses the approval.
    async fn approving_user(
        &self,
        reauth: &Reauthentication,
        session: Option<&str>,
    ) -> Result<Option<User>> {
        let named = reauth.user.parse().ok();
        if let Some(value) = session
            && let Some((_, user)) = self.live_session(value).await?
            && Some(user.id) != named
        {
            return Err(Error::new(
                ErrorCode::AuthForbidden,
                "This browser is signed in to another account than the one that is approving. \
                 Nothing was granted.",
            ));
        }
        match named {
            Some(id) => self.inner.store.user(id).await.map_err(db),
            None => Ok(None),
        }
    }

    /// Takes `n` of the turns to check a SAML response and holds them
    /// until the permit is dropped, so that a test can make posts wait.
    #[cfg(any(test, feature = "testing"))]
    pub async fn hold_saml_checks(&self, n: u32) -> tokio::sync::OwnedSemaphorePermit {
        Arc::clone(&self.inner.saml_checks)
            .acquire_many_owned(n)
            .await
            .expect("the semaphore is never closed")
    }

    /// Records a refusal, at most [`REFUSAL_EVENTS_PER_WINDOW`] events of a
    /// provider a minute; the others are counted.
    fn saml_refused(&self, provider: &External, reason: &str, client_addr: IpAddr) {
        let now = self.now();
        let allowed = self.inner.refusal_events.note(
            provider.id(),
            now,
            REFUSAL_EVENT_WINDOW,
            REFUSAL_EVENTS_PER_WINDOW,
        );
        if let Some(count) = allowed.held_back {
            self.record_held_back(provider.id(), count, now);
        }
        if allowed.record {
            let mut event = Event::new("sign_in.provider_refused", now);
            event.source_addr = Some(client_addr);
            event.detail = json!({ "provider": provider.id(), "reason": reason });
            self.record(event);
        }
    }

    fn record_held_back(&self, provider: &str, count: u64, now: Millis) {
        self.record(
            Event::new("sign_in.provider_refused_suppressed", now)
                .detail(json!({ "provider": provider, "count": count })),
        );
    }

    /// Records the counts of refusals held back in windows that have
    /// passed. Part of [`Auth::sweep`].
    pub(crate) fn record_passed_refusal_counts(&self) {
        let now = self.now();
        for (provider, count) in self.inner.refusal_events.passed(now, REFUSAL_EVENT_WINDOW) {
            self.record_held_back(&provider, count, now);
        }
    }
}
