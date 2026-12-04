//! Sign-in through a SAML provider (stage 3c, §1.4 to §1.7): the waiting
//! sign-ins of `saml_requests` and the browser's nonce cookie, the checks
//! before a response is read, and the one transaction that ends a sign-in.
//!
//! The response's own checks are [`crate::saml`]'s; the identity then
//! becomes an account by the rules of every provider
//! ([`Auth::account_of`]).

use crate::accounts::{CallbackOutcome, ProviderStart, StartCookie, signed_in_just_now};
use crate::flow::{FLOW_LIFE, MAX_RETURN_BYTES, Reauthentication};
use crate::limit::client_net;
use crate::provider::{External, saml_addresses, saml_mapping};
use crate::saml::{Reason, Refusal, Tracker, is_relay_state};
use crate::{Auth, MINUTE, db, internal, random_value};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use openseat_store::model::{Millis, SamlFinish, SamlRequest};
use openseat_store::repo::Store;
use openseat_types::config::ProviderKind;
use openseat_types::event::Event;
use openseat_types::{Error, ErrorCode, Result};
use serde_json::json;
use std::net::IpAddr;
use std::sync::Arc;

/// At most this many sign-ins may wait for one client address (an IPv6
/// address by its /64)...
pub const WAITING_PER_NET: u32 = 10;
/// ...and this many in all.
pub const WAITING_IN_ALL: u32 = 10_000;
/// One client address may post this many responses within
/// [`POST_WINDOW`].
pub const POSTS_PER_WINDOW: u32 = 30;
pub const POST_WINDOW: Millis = MINUTE;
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
            created_at: now,
            expires_at: now + FLOW_LIFE,
        };
        let stored = self
            .inner
            .store
            .insert_saml_request(&row, WAITING_PER_NET, WAITING_IN_ALL)
            .await
            .map_err(db)?;
        if !stored {
            return Err(Error::new(
                ErrorCode::AuthThrottled,
                "Too many sign-ins are waiting to be finished. Finish one, or wait ten minutes, \
                 and try again.",
            )
            .with_detail(json!({ "retry_after_seconds": FLOW_LIFE / crate::SECOND })));
        }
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
    /// ([`refusal_reason`]). A refusal deletes nothing, so that a junk post
    /// from another site cannot cancel a sign-in in progress. One client
    /// address may post [`POSTS_PER_WINDOW`] times a minute.
    pub async fn finish_saml_sign_in(&self, post: AcsPost<'_>) -> Result<CallbackOutcome> {
        let provider = Arc::clone(self.provider(post.provider_id)?);
        if provider.config.kind != ProviderKind::Saml {
            return Err(Error::new(
                ErrorCode::RequestNotFound,
                "This Hub has no SAML sign-in provider with that id.",
            ));
        }
        if !self
            .inner
            .acs_posts
            .allow(post.client_addr, self.now(), POST_WINDOW, POSTS_PER_WINDOW)
        {
            return Err(crate::local::throttled(POST_WINDOW));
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

    async fn finish_saml(
        &self,
        provider: &External,
        post: AcsPost<'_>,
    ) -> std::result::Result<CallbackOutcome, Failure> {
        let now = self.now();
        // Before anything is parsed: the browser's binding (§1.5).
        let key = post.relay_state;
        if !is_relay_state(key) {
            return Err(refused(
                Reason::RelayState,
                "the RelayState is not a key of the Hub's",
            ));
        }
        let store = &self.inner.store;
        let row = store.saml_request(key).await.map_err(db)?;
        let Some(row) = row.filter(|r| r.provider_id == provider.id() && r.expires_at > now) else {
            return Err(refused(
                Reason::NoRequest,
                "no sign-in of this provider waits with that key",
            ));
        };
        let nonce = self
            .cookies()
            .read_saml(post.cookie_header, key, post.https);
        let Some(nonce) = nonce else {
            return Err(refused(
                Reason::Cookie,
                "the browser has no cookie of that sign-in",
            ));
        };
        if !openseat_secrets::token_hash_matches(nonce, &row.nonce_hash) {
            return Err(refused(
                Reason::Cookie,
                "the browser's cookie is not the one of that sign-in",
            ));
        }
        let tracker = Tracker::from_bytes(&row.tracker)
            .filter(|t| t.request_id() == row.request_id)
            .ok_or(Failure::Refused(Refusal::new(
                Reason::Tracker,
                "the stored request cannot be read",
            )))?;
        provider.usable()?;
        let setup = Arc::clone(provider.saml_setup()?);
        // The library's work, on the blocking pool; a panic inside it is a
        // refusal (`library_panic`).
        let response = post.saml_response.to_vec();
        let assertion =
            tokio::task::spawn_blocking(move || setup.consume(&response, &tracker, now))
                .await
                .map_err(|_| internal("the check of the response did not finish"))?
                .map_err(Failure::Refused)?;
        self.check_issuer(provider).await?;
        let identity = &assertion.identity;
        let reauth = match (row.reauth_device, row.reauth_user) {
            (Some(device), Some(user)) => Some(Reauthentication { device, user }),
            _ => None,
        };
        let finished = |result: SamlFinish| match result {
            SamlFinish::Done => Ok(()),
            SamlFinish::RequestGone => Err(refused(
                Reason::NoRequest,
                "the sign-in was finished by another response",
            )),
            SamlFinish::Replayed => Err(refused(Reason::Replayed, "the assertion was used before")),
        };
        if let Some(reauth) = reauth {
            // Check 11 first: the request gives one use, whatever comes.
            finished(
                store
                    .finish_saml_sign_in(
                        key,
                        provider.id(),
                        &assertion.assertion_id,
                        assertion.replay_until,
                        None,
                        now,
                    )
                    .await
                    .map_err(db)?,
            )?;
            let signed_in = match post.session {
                Some(value) => self.live_session(value).await?.map(|(_, user)| user),
                None => match reauth.user.parse() {
                    Ok(id) => store.user(id).await.map_err(db)?,
                    Err(_) => None,
                },
            };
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
        let proved_now = signed_in_just_now(identity.auth_time, now);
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
        // Check 11, with the session in the same transaction.
        finished(
            store
                .finish_saml_sign_in(
                    key,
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
