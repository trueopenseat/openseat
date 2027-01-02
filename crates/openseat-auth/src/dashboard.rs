//! The dashboard's token (design `dashboard.md`, §4).
//!
//! The dashboard is a page on a host of its own, with no cookie. It gets a
//! token by the exchange a space uses for its content session:
//!
//! 1. it keeps a random secret in memory and sends the browser to the
//!    Hub with the digest of the secret (`challenge`);
//! 2. the Hub, for a signed-in browser, gives a one-time code
//!    ([`Auth::authorize_dashboard`]), good for a minute;
//! 3. the dashboard gives the API the code and the secret
//!    ([`Auth::exchange_dashboard_code`]) and gets a token of the form
//!    `dashboard`.
//!
//! The token lives ten minutes and is bound to the sign-in session it was
//! issued for: it is good only while that session is, and it never
//! extends the session. Before it ends the dashboard presents it for a
//! successor ([`Auth::renew_dashboard_token`]); the successor replaces it.
//! A replaced token that turns up again means a copy exists: every
//! dashboard token of the session ends, and the event
//! `dashboard.token_reused` is recorded.
//!
//! What such a token may do is the table of the Hub's API, enforced where
//! requests are authenticated; this crate only says whose request it is.

use crate::cache::TokenLookup;
use crate::{Auth, DashboardSession, MINUTE, Principal, SECOND, db, random_value};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use openseat_store::model::{
    AuthCodeId, DashboardCode, DashboardIssue, Millis, Session, Token, User,
};
use openseat_store::repo::Store;
use openseat_types::api::auth::{
    DASHBOARD_CODE_SECS, DASHBOARD_TOKEN_PREFIX, DASHBOARD_TOKEN_SECS, DASHBOARD_VALUE_LEN,
};
use openseat_types::api::tokens::{TokenForm, TokenScope};
use openseat_types::event::Event;
use openseat_types::id::{SessionId, TokenId};
use openseat_types::{Error, ErrorCode, Result};
use sha2::{Digest, Sha256};
use std::net::IpAddr;

/// How long a dashboard token lives.
pub const TOKEN_LIFE: Millis = DASHBOARD_TOKEN_SECS as Millis * SECOND;
/// How long the code of the exchange can be used.
pub const CODE_LIFE: Millis = DASHBOARD_CODE_SECS as Millis * SECOND;
/// The longest a secret may be; the shortest is a digest's length.
const SECRET_MAX: usize = 128;
/// An administrator's reads need a sign-in this recent (design, C7).
/// How long after its replacement a token is still accepted (DB-25 (1)):
/// the calls the dashboard had in flight when it renewed.
pub const REPLACED_GRACE: Millis = 30 * 1000;

/// The most codes a session holds unused; the oldest goes (DB-25 (6)).
pub const MAX_UNUSED_CODES: i64 = openseat_store::repo::MAX_UNUSED_DASHBOARD_CODES;

pub const FRESH_SIGN_IN: Millis = 15 * MINUTE;

/// What the Hub's step of the exchange decided.
#[derive(Debug, PartialEq, Eq)]
pub enum DashboardAuthorized {
    /// The browser has no session, or its session is over: sign in first.
    SignInRequired,
    /// The browser is signed in. The code goes back to the dashboard.
    Code(String),
}

/// A token just issued.
pub struct IssuedDashboard {
    pub value: String,
    pub expires_at: Millis,
}

impl std::fmt::Debug for IssuedDashboard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedDashboard")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// The refusal of what a dashboard token may not do.
pub fn review_required() -> Error {
    Error::new(
        ErrorCode::AuthReviewRequired,
        "The dashboard's token may not do this on its own. Do it with the command line, or in \
         the Hub's own pages, where you confirm it yourself.",
    )
}

fn refused() -> Error {
    Error::new(
        ErrorCode::AuthForbidden,
        "The code is not valid or has expired. Go through the Hub again.",
    )
}

fn invalid_credentials() -> Error {
    Error::new(
        ErrorCode::AuthInvalidCredentials,
        "The token is not valid. Go through the Hub again.",
    )
}

/// Whether a value has the form of a digest or a code: 43 characters of
/// base64url.
fn is_value_shape(value: &str) -> bool {
    value.len() == DASHBOARD_VALUE_LEN
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The challenge a secret has: its SHA-256 digest, base64url without
/// padding.
pub fn challenge_of(secret: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(secret.as_bytes()))
}

/// Whether a value has the form of a dashboard token.
pub fn is_dashboard_token_shape(value: &str) -> bool {
    value.starts_with(DASHBOARD_TOKEN_PREFIX) && value.len() <= 128
}

impl<S: Store + Clone + 'static> Auth<S> {
    /// Step 2, at the Hub: for the browser with the sign-in session
    /// `session_value`, a code that the dashboard exchanges, with the
    /// secret whose digest is `challenge`, for a token.
    pub async fn authorize_dashboard(
        &self,
        session_value: Option<&str>,
        challenge: &str,
    ) -> Result<DashboardAuthorized> {
        if !is_value_shape(challenge) {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                "The challenge must be the digest of the secret: 43 characters of base64url.",
            ));
        }
        let Some(value) = session_value else {
            return Ok(DashboardAuthorized::SignInRequired);
        };
        // Asking for a code is no use of the session (DB-25 (5)): it does not
        // keep the session alive.
        let Some((session, user)) = self.live_session_touching(value, false).await? else {
            return Ok(DashboardAuthorized::SignInRequired);
        };
        if user.must_change_password {
            return Ok(DashboardAuthorized::SignInRequired);
        }
        let now = self.now();
        let code = random_value()?;
        let row = DashboardCode {
            id: AuthCodeId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            code_hash: openseat_secrets::token_hash(&code),
            challenge_hash: openseat_secrets::token_hash(challenge),
            session_id: session.id,
            expires_at: now + CODE_LIFE,
            used_at: None,
        };
        self.inner
            .store
            .insert_dashboard_code(&row)
            .await
            .map_err(db)?;
        Ok(DashboardAuthorized::Code(code))
    }

    /// Step 3: the token for a code and the secret behind its challenge.
    /// The code is used up by the first call, whatever its outcome.
    pub async fn exchange_dashboard_code(
        &self,
        code: &str,
        secret: &str,
    ) -> Result<IssuedDashboard> {
        let store = &self.inner.store;
        let now = self.now();
        let secret_shaped = (DASHBOARD_VALUE_LEN..=SECRET_MAX).contains(&secret.len());
        let used = if is_value_shape(code) {
            let hash = openseat_secrets::token_hash(code);
            store.use_dashboard_code(&hash, now).await.map_err(db)?
        } else {
            None
        };
        let Some(used) = used.filter(|_| secret_shaped) else {
            return Err(refused());
        };
        if !openseat_secrets::token_hash_matches(&challenge_of(secret), &used.challenge_hash) {
            return Err(refused());
        }
        let (session, user) = self
            .bound_session(used.session_id)
            .await?
            .ok_or_else(refused)?;
        let issued = self.issue_dashboard(&user, &session, None, now).await?;
        match issued {
            Some(issued) => Ok(issued),
            None => Err(refused()),
        }
    }

    /// A successor for the token presented, which it replaces. Does not
    /// count as activity of the session. A token that was replaced
    /// already, or that is bound to a session that is over, ends the
    /// session's dashboard tokens.
    pub async fn renew_dashboard_token(
        &self,
        presented: &str,
        source_addr: Option<IpAddr>,
    ) -> Result<IssuedDashboard> {
        let found = self
            .dashboard_lookup(presented, source_addr, Lookup::Request)
            .await?;
        let now = self.now();
        // A second renewal of one token is use of a replaced token at once,
        // within the grace or not (DB-27 (3)): each tab has a token of its
        // own, so the dashboard never renews one twice, and whoever does
        // holds a copy.
        if found.replaced_at.is_some() {
            return Err(self
                .token_reused(&found.user, found.session_id, source_addr)
                .await);
        }
        let (session, user) = self
            .bound_session(found.session_id)
            .await?
            .ok_or_else(invalid_credentials)?;
        match self
            .issue_dashboard(&user, &session, Some(found.token), now)
            .await?
        {
            Some(issued) => Ok(issued),
            // Another renewal replaced it between the look-up and now: two
            // renewals of one token, and one of them is a copy (DB-27 (3)).
            None => Err(self.token_reused(&user, session.id, source_addr).await),
        }
    }

    /// The principal of a token of the `dashboard` form. Fails with
    /// `auth.invalid_credentials` when the token is unknown, replaced, or
    /// bound to a session that is over; a replaced token also ends the
    /// session's dashboard tokens.
    pub(crate) async fn authenticate_dashboard(
        &self,
        value: &str,
        source_addr: Option<IpAddr>,
    ) -> Result<Principal> {
        self.authenticate_dashboard_as(value, source_addr, Lookup::Request)
            .await
    }

    /// The principal of the dashboard's token for a followed stream that
    /// checks its caller again (DB-25 (1)): the token it was opened with,
    /// replaced or not, expired or not, is good as long as its session and
    /// its user are. A stream opened with a token that was already replaced
    /// (`opened_replaced` is when) ends with the grace after that (DB-27 (2)).
    pub(crate) async fn authenticate_dashboard_again(
        &self,
        value: &str,
        source_addr: Option<IpAddr>,
        opened_replaced: Option<Millis>,
    ) -> Result<Principal> {
        self.authenticate_dashboard_as(value, source_addr, Lookup::Stream { opened_replaced })
            .await
    }

    async fn authenticate_dashboard_as(
        &self,
        value: &str,
        source_addr: Option<IpAddr>,
        mode: Lookup,
    ) -> Result<Principal> {
        let found = self.dashboard_lookup(value, source_addr, mode).await?;
        let (session, _) = self
            .bound_session(found.session_id)
            .await?
            .ok_or_else(invalid_credentials)?;
        let roles = self.roles()?;
        Ok(Principal {
            role: found.user.role,
            user: found.user,
            groups: found.groups,
            galaxies: found.galaxies,
            scopes: Some(vec![TokenScope::Read.into(), TokenScope::RUN.into()]),
            session: None,
            token: Some(found.token),
            signed_in_at: None,
            login_token: false,
            session_signed_in_at: None,
            session_started_at: None,
            dashboard: Some(DashboardSession {
                session: session.id,
                signed_in_at: session.signed_in_at,
                replaced_at: found.replaced_at,
            }),
            source_addr,
            roles,
        })
    }

    async fn dashboard_lookup(
        &self,
        value: &str,
        source_addr: Option<IpAddr>,
        mode: Lookup,
    ) -> Result<Found> {
        let looked = match mode {
            Lookup::Request => {
                self.inner
                    .cache
                    .token_lookup_of(value, TokenForm::Dashboard)
                    .await
            }
            Lookup::Stream { .. } => self.inner.cache.token_lookup_dashboard_again(value).await,
        };
        let found = match looked {
            TokenLookup::Found(found) => found,
            TokenLookup::Unknown => return Err(invalid_credentials()),
            TokenLookup::Expired => {
                return Err(Error::new(
                    ErrorCode::AuthTokenExpired,
                    "The token has expired. Go through the Hub again.",
                ));
            }
            TokenLookup::Unavailable => {
                return Err(Error::new(
                    ErrorCode::StorageDatabaseUnavailable,
                    "The database is unavailable, so the token cannot be checked. Try again \
                     shortly.",
                ));
            }
        };
        let binding = self
            .inner
            .store
            .dashboard_binding(found.token.id)
            .await
            .map_err(db)?
            .ok_or_else(invalid_credentials)?;
        let mut replaced_at = None;
        if let Some(at) = binding.replaced_at {
            let within_grace = self.now() - at <= REPLACED_GRACE;
            match mode {
                // A stream keeps the token it was opened with, unless it was
                // opened with one already replaced: that ends with the grace,
                // and is no theft (the stream was opened within it).
                Lookup::Stream {
                    opened_replaced: None,
                } => replaced_at = Some(at),
                Lookup::Stream {
                    opened_replaced: Some(_),
                } if within_grace => replaced_at = Some(at),
                Lookup::Stream { .. } => return Err(invalid_credentials()),
                // A call in flight at the renewal.
                Lookup::Request if within_grace => replaced_at = Some(at),
                // Long after: a copy of it may be in use.
                Lookup::Request => {
                    return Err(self
                        .token_reused(&found.user, binding.session_id, source_addr)
                        .await);
                }
            }
        }
        Ok(Found {
            replaced_at,
            token: found.token.id,
            session_id: binding.session_id,
            user: found.user,
            groups: found.groups,
            galaxies: found.galaxies,
        })
    }

    /// The session a token is bound to, with its user, while both are
    /// good. Does not touch the session: a dashboard token never keeps it
    /// alive.
    async fn bound_session(&self, id: SessionId) -> Result<Option<(Session, User)>> {
        let store = &self.inner.store;
        let now = self.now();
        let Some(session) = store.session(id).await.map_err(db)? else {
            return Ok(None);
        };
        if session.expires_at <= now {
            return Ok(None);
        }
        let user = store.user(session.user_id).await.map_err(db)?;
        Ok(user
            .filter(|u| !u.disabled && !u.must_change_password)
            .map(|user| (session, user)))
    }

    /// Stores a token for `session`, replacing `replaces`. `None` when
    /// `replaces` was not the current token of the session.
    async fn issue_dashboard(
        &self,
        user: &User,
        session: &Session,
        replaces: Option<TokenId>,
        now: Millis,
    ) -> Result<Option<IssuedDashboard>> {
        let value = format!("{DASHBOARD_TOKEN_PREFIX}{}", random_value()?);
        // Never past the session: the token ends with it.
        let expires_at = (now + TOKEN_LIFE).min(session.expires_at);
        let token = Token {
            id: TokenId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            user_id: user.id,
            hash: openseat_secrets::token_hash(&value),
            scopes: vec![TokenScope::Read.to_string(), TokenScope::RUN.to_string()],
            expires_at,
            last_used_at: None,
            label: "dashboard".to_owned(),
            interactive: false,
            signed_in_at: None,
            form: TokenForm::Dashboard,
        };
        let issued = self
            .inner
            .store
            .issue_dashboard_token(&token, session.id, replaces, now)
            .await
            .map_err(db)?;
        Ok(match issued {
            DashboardIssue::Issued => Some(IssuedDashboard { value, expires_at }),
            DashboardIssue::NotCurrent => None,
        })
    }

    /// Ends every dashboard token of the session, records the event, and
    /// gives the refusal.
    async fn token_reused(
        &self,
        user: &User,
        session: SessionId,
        source_addr: Option<IpAddr>,
    ) -> Error {
        let ended = self.inner.store.end_dashboard_tokens(session).await;
        let mut event =
            Event::new("dashboard.token_reused", self.now()).actor(user.id, source_addr);
        event.detail = serde_json::json!({ "ended": ended.as_ref().copied().unwrap_or(0) });
        self.record(event);
        match ended {
            Ok(_) => Error::new(
                ErrorCode::AuthInvalidCredentials,
                "This token was replaced and has been used again, so a copy of it may exist. \
                 Every dashboard token of this session has ended. Go through the Hub again.",
            ),
            Err(e) => db(e),
        }
    }
}

/// Who asks for the token's principal.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lookup {
    /// A request of the API.
    Request,
    /// A followed stream that checks its caller again; `opened_replaced` is
    /// when the token it was opened with was replaced, if it already was.
    Stream { opened_replaced: Option<Millis> },
}

struct Found {
    /// When the token was replaced (a renewal made a successor), if it was.
    replaced_at: Option<Millis>,
    token: TokenId,
    session_id: SessionId,
    user: User,
    groups: Vec<openseat_store::model::Group>,
    galaxies: std::sync::Arc<crate::permissions::HeldGalaxies>,
}
