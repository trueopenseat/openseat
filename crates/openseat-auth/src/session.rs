//! Sign-in sessions, content sessions, the code and `state` of the
//! content-session flow, and the cookies.

use crate::access::{self, SpaceAccess, Subject};
use crate::{Auth, DAY, HOUR, MINUTE, SECOND, db, random_value};
use openseat_store::model::{
    AuthCode as CodeRow, AuthCodeId, ContentSession, ContentSessionId, Millis, Session,
    SessionAddress, User,
};
use openseat_store::repo::Store;
use openseat_types::api::addresses::AddressKind;
use openseat_types::event::Event;
use openseat_types::id::{AddressId, SessionId, SpaceId};
use openseat_types::permissions::Perm;
use openseat_types::ports::{
    AuthCode, ContentSessionGrant, ContentSessionStart, ContentSessionValue, HostSessionGrant,
    Place, RedirectUrl, ReturnPath, SignPurpose, StateValue,
};
use openseat_types::{Error, ErrorCode, Result};
use std::net::IpAddr;

/// A sign-in session ends after this long without a request.
pub const SESSION_IDLE: Millis = 12 * HOUR;
/// A sign-in session ends this long after sign-in at the latest, unless
/// `auth.session_max` says otherwise.
pub const SESSION_MAX: Millis = 7 * DAY;
/// How long the code of the content-session flow can be exchanged.
pub const CODE_LIFE: Millis = 60 * SECOND;
/// How long a `state` and its cookie are good for.
pub const STATE_LIFE: Millis = 10 * MINUTE;
/// A use is written to the database at most this often.
pub const TOUCH_INTERVAL: Millis = MINUTE;

/// The path under every space host that belongs to the Hub.
pub const RESERVED_PATH: &str = "/.openseat";
/// Where a space's host receives the code.
pub const CALLBACK_PATH: &str = "/.openseat/callback";
/// Where the Hub host decides whether to hand out a code.
pub const AUTHORIZE_PATH: &str = "/auth/authorize";

/// The first line of a state's payload. A state is also signed for a
/// purpose of its own, so a routing value can never pass for one.
const STATE_TAG: &str = "openseat.state.v2";

/// When a session that was used at `now` ends if it is not used again.
/// `max` is `auth.session_max`; `not_after` the end its provider set, if
/// any (a SAML assertion's `SessionNotOnOrAfter`).
pub(crate) fn session_expiry(
    created_at: Millis,
    now: Millis,
    max: Millis,
    not_after: Option<Millis>,
) -> Millis {
    let end = (now + SESSION_IDLE).min(created_at + max);
    not_after.map_or(end, |at| end.min(at))
}

/// The latest a content session of `session` may end: with the longest
/// life of its sign-in session.
fn content_session_end(session: &Session, max: Millis) -> Millis {
    let end = session.created_at + max;
    session.not_after.map_or(end, |at| end.min(at))
}

/// The cookies of §8.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CookieKind {
    /// The sign-in session, on the Hub host.
    Session,
    /// The content session, on a space's host.
    Content,
    /// The signed routing value, on a space's host.
    Route,
    /// The `state` of a flow in progress, on a space's host.
    State,
    /// A sign-in through a provider in progress, on the Hub host.
    Flow,
    /// Connecting an account to an integration in progress, on the Hub
    /// host (stage 2b).
    Connect,
    /// The reference to a connection waiting for its confirmation, on the
    /// Hub host (stage 2b).
    Pending,
    /// The identities of host accounts that signed in from this browser,
    /// on the Hub host (stage 3c).
    Known,
    /// The user code of a device request that the person must sign in
    /// again to approve, on the Hub host. Only the Hub's own approval page
    /// sets it, so a link from elsewhere cannot give a code to the form.
    Device,
}

impl CookieKind {
    const fn base_name(self) -> &'static str {
        match self {
            CookieKind::Session => "openseat_session",
            CookieKind::Content => "openseat_content",
            CookieKind::Route => "openseat_route",
            CookieKind::State => "openseat_state",
            CookieKind::Flow => "openseat_flow",
            CookieKind::Connect => "openseat_connect",
            CookieKind::Pending => "openseat_pending",
            CookieKind::Known => "openseat_known",
            CookieKind::Device => "openseat_device",
        }
    }
}

/// Builds and reads the cookies. Each method takes whether the request
/// arrived over HTTPS, as the hub worked out from the listener and the
/// trusted proxies.
///
/// Over HTTPS a cookie has the `__Host-` prefix and `Secure`. Over plain
/// HTTP no cookie is set, unless `server.allow_insecure_cookies` is true;
/// then the cookie has neither, because a browser refuses a `__Host-`
/// cookie that is not `Secure`.
#[derive(Clone, Copy, Debug)]
pub struct Cookies {
    allow_insecure: bool,
}

impl Cookies {
    pub fn new(allow_insecure_cookies: bool) -> Self {
        Self {
            allow_insecure: allow_insecure_cookies,
        }
    }

    /// The name of the cookie for such a request, or `None` when no cookie
    /// may be used on it.
    pub fn name(&self, kind: CookieKind, https: bool) -> Option<String> {
        if https {
            Some(format!("__Host-{}", kind.base_name()))
        } else if self.allow_insecure {
            Some(kind.base_name().to_owned())
        } else {
            None
        }
    }

    fn attributes(https: bool) -> &'static str {
        if https {
            "HttpOnly; Secure; SameSite=Lax; Path=/"
        } else {
            "HttpOnly; SameSite=Lax; Path=/"
        }
    }

    /// The `Set-Cookie` value that sets the cookie. `None` when no cookie
    /// may be set on this request, or when the value could not be a cookie
    /// value.
    pub fn set(&self, kind: CookieKind, value: &str, https: bool) -> Option<String> {
        let name = self.name(kind, https)?;
        let plain = !value.is_empty()
            && value
                .bytes()
                .all(|b| b.is_ascii_graphic() && !matches!(b, b';' | b',' | b'"' | b'\\'));
        if !plain {
            return None;
        }
        let attributes = Self::attributes(https);
        Some(match kind {
            CookieKind::State
            | CookieKind::Flow
            | CookieKind::Connect
            | CookieKind::Pending
            | CookieKind::Device => {
                format!(
                    "{name}={value}; {attributes}; Max-Age={}",
                    STATE_LIFE / SECOND
                )
            }
            CookieKind::Known => format!(
                "{name}={value}; {attributes}; Max-Age={}",
                crate::pam::known::KNOWN_LIFE / SECOND
            ),
            _ => format!("{name}={value}; {attributes}"),
        })
    }

    /// The `Set-Cookie` value that removes the cookie.
    pub fn clear(&self, kind: CookieKind, https: bool) -> Option<String> {
        let name = self.name(kind, https)?;
        Some(format!("{name}=; {}; Max-Age=0", Self::attributes(https)))
    }

    /// The value of the cookie in a `Cookie` header. `None` when it is
    /// absent, empty, or sent twice: of two values neither can be trusted.
    pub fn read<'a>(
        &self,
        cookie_header: &'a str,
        kind: CookieKind,
        https: bool,
    ) -> Option<&'a str> {
        let name = self.name(kind, https)?;
        read_named(cookie_header, &name)
    }

    /// The `Set-Cookie` value of the cookie a start of a sign-in sets.
    /// `None` when it may not be set on this request.
    pub fn start(&self, start: &crate::accounts::ProviderStart, https: bool) -> Option<String> {
        match &start.cookie {
            crate::accounts::StartCookie::Flow(value) => self.set(CookieKind::Flow, value, https),
            crate::accounts::StartCookie::Saml { key, nonce } => self.set_saml(key, nonce, https),
        }
    }

    /// The name of the cookie of the waiting SAML sign-in with this key
    /// (stage 3c, §1.4). Only over HTTPS: the cookie must be `Secure` to
    /// be sent with the provider's cross-site post, and only a `__Host-`
    /// cookie cannot be set by a space on a sibling host. A key that is not
    /// one of the Hub's has no cookie.
    fn saml_name(key: &str, https: bool) -> Option<String> {
        (https && crate::saml::is_relay_state(key)).then(|| format!("{SAML_COOKIE_PREFIX}{key}"))
    }

    /// The `Set-Cookie` value of the cookie of a waiting SAML sign-in, which
    /// holds its nonce. `None` over plain HTTP.
    pub fn set_saml(&self, key: &str, nonce: &str, https: bool) -> Option<String> {
        let name = Self::saml_name(key, https)?;
        let plain = !nonce.is_empty()
            && nonce
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        plain.then(|| {
            format!(
                "{name}={nonce}; Path=/; Secure; HttpOnly; SameSite=None; Max-Age={}",
                STATE_LIFE / SECOND
            )
        })
    }

    /// The `Set-Cookie` value that removes the cookie of a SAML sign-in.
    pub fn clear_saml(&self, key: &str, https: bool) -> Option<String> {
        let name = Self::saml_name(key, https)?;
        Some(format!(
            "{name}=; Path=/; Secure; HttpOnly; SameSite=None; Max-Age=0"
        ))
    }

    /// The nonce in the cookie of the SAML sign-in with this key, as
    /// [`Cookies::read`] reads a cookie: only the `__Host-` name counts,
    /// so a cookie of another name planted for the parent domain is never
    /// read.
    pub fn read_saml<'a>(&self, cookie_header: &'a str, key: &str, https: bool) -> Option<&'a str> {
        let name = Self::saml_name(key, https)?;
        read_named(cookie_header, &name)
    }
}

/// The value of the cookie `name`: `None` when it is absent, empty, or sent
/// twice.
fn read_named<'a>(cookie_header: &'a str, name: &str) -> Option<&'a str> {
    let mut found = None;
    for pair in cookie_header.split(';') {
        let Some((n, v)) = pair.trim().split_once('=') else {
            continue;
        };
        if n == name {
            if found.is_some() {
                return None;
            }
            found = Some(v);
        }
    }
    found.filter(|v| !v.is_empty())
}

/// The start of the name of a waiting SAML sign-in's cookie; the key
/// follows.
pub const SAML_COOKIE_PREFIX: &str = "__Host-openseat_saml_";

/// A new sign-in session.
#[derive(Clone, PartialEq, Eq)]
pub struct SignIn {
    /// The value for the session cookie. It is not stored.
    pub value: String,
    pub session: Session,
    pub user: User,
}

// The value is a credential and must not reach a log.
impl std::fmt::Debug for SignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignIn")
            .field("session", &self.session.id)
            .field("user", &self.user.name)
            .finish_non_exhaustive()
    }
}

/// What the Hub host's authorize step decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Authorized {
    /// Send the browser back to the space's callback with a code.
    Redirect(RedirectUrl),
    /// `host` mode: show a page of the Hub whose form posts the code to
    /// the content host. The code is in no address; see
    /// [`Auth::finish_host_session`] for why.
    Post {
        /// The callback at the root of the content host.
        action: RedirectUrl,
        code: AuthCode,
        state: StateValue,
    },
    /// Nobody is signed in: show the sign-in page, then authorize again.
    SignInRequired,
    /// The user may not open the space: show the "access denied" page.
    Denied,
}

/// What a verified `state` says.
struct State {
    space_id: SpaceId,
    /// The address the browser came in on, and returns to.
    address_id: AddressId,
    issued_at: Millis,
    return_path: String,
}

fn flow_refused() -> Error {
    Error::new(
        ErrorCode::AuthForbidden,
        "The sign-in for this space has expired or is not valid. Open the space again.",
    )
}

impl<S: Store + Clone + 'static> Auth<S> {
    /// The live browser sessions owned by the signed-in person.
    pub async fn own_sessions(&self, actor: &crate::Principal) -> Result<Vec<Session>> {
        if actor.session.is_none() {
            return Err(Error::new(
                ErrorCode::AuthForbidden,
                "Sign in with a browser to read your sessions.",
            ));
        }
        let mut rows = self
            .inner
            .store
            .sessions_of_user(actor.user.id)
            .await
            .map_err(db)?;
        rows.retain(|row| row.expires_at > self.now());
        Ok(rows)
    }

    /// A signed form value bound to this browser session and the sessions page.
    pub fn sessions_form_token(&self, actor: &crate::Principal) -> Result<String> {
        let session = actor.session.ok_or_else(|| {
            Error::new(
                ErrorCode::AuthForbidden,
                "Sign in with a browser to change your sessions.",
            )
        })?;
        let payload = format!("openseat.sessions.form.v1\n{session}\n{}", actor.user.id);
        Ok(self
            .inner
            .signer
            .sign(SignPurpose::State, payload.as_bytes()))
    }

    /// Checks the form before ending any session.
    pub fn check_sessions_form(&self, actor: &crate::Principal, token: &str) -> Result<()> {
        let session = actor.session.ok_or_else(|| {
            Error::new(
                ErrorCode::AuthForbidden,
                "Sign in with a browser to change your sessions.",
            )
        })?;
        let expected = format!("openseat.sessions.form.v1\n{session}\n{}", actor.user.id);
        if self
            .inner
            .signer
            .verify(SignPurpose::State, token)
            .as_deref()
            != Some(expected.as_bytes())
        {
            return Err(Error::new(
                ErrorCode::AuthForbidden,
                "The form has expired or is invalid. Reload your sessions page.",
            ));
        }
        Ok(())
    }

    /// Ends one of the person's own sessions, and with it the approvals of
    /// a command-line sign-in that the person made and no poll has taken
    /// (DB-32). A session of another person, and one that does not
    /// exist, are refused alike, as not found. Connect tokens and API
    /// tokens are not touched: they are listed and ended on the tokens
    /// page.
    pub async fn sign_out_own_session(
        &self,
        actor: &crate::Principal,
        id: SessionId,
    ) -> Result<()> {
        if actor.session.is_none() {
            return Err(Error::new(
                ErrorCode::AuthForbidden,
                "Sign in with a browser to change your sessions.",
            ));
        }
        let row = self.inner.store.session(id).await.map_err(db)?;
        if !row.is_some_and(|row| row.user_id == actor.user.id) {
            return Err(Error::new(
                ErrorCode::RequestNotFound,
                "That session was not found. Reload your sessions page.",
            ));
        }
        self.sign_out(id).await?;
        self.end_unclaimed_approvals(actor.user.id).await
    }

    /// Ends the approvals of a command-line sign-in that `user` made and
    /// that no poll has turned into a token yet. The row of an approval
    /// does not say which session made it, so every unclaimed approval of
    /// the user goes; a command line that was waiting asks again.
    pub(crate) async fn end_unclaimed_approvals(
        &self,
        user: openseat_types::id::UserId,
    ) -> Result<()> {
        self.inner
            .store
            .delete_approved_device_codes_of_user(user)
            .await
            .map_err(db)?;
        Ok(())
    }

    /// `auth.session_max` in milliseconds.
    pub(crate) fn session_max(&self) -> Millis {
        i64::try_from(self.inner.config.session_max.as_millis()).unwrap_or(SESSION_MAX)
    }

    /// The cookie builder for this server.
    pub fn cookies(&self) -> Cookies {
        Cookies::new(self.inner.config.allow_insecure_cookies)
    }

    /// Signs a user in with a user name and password and starts a session
    /// with a new value. Fails with `auth.invalid_credentials`,
    /// `auth.throttled`, or `auth.password_change_required` (whose detail
    /// carries the change token) for an account with a one-time password.
    pub async fn sign_in(
        &self,
        username: &str,
        password: &str,
        client_addr: IpAddr,
    ) -> Result<SignIn> {
        let user = self.verified_user(username, password, client_addr).await?;
        let signed_in = self.create_session(user, true).await?;
        let mut event =
            Event::new("sign_in.succeeded", self.now()).actor(signed_in.user.id, Some(client_addr));
        event.detail = serde_json::json!({ "user": signed_in.user.name, "by": "password" });
        self.record(event);
        Ok(signed_in)
    }

    /// Starts a sign-in session for an account that has proved who it is.
    ///
    /// `proved_now` says whether the person proved who they are just now:
    /// by a password the Hub checked, or at a provider that was asked to
    /// sign them in again (`prompt=login` and `max_age=0`, or `ForceAuthn`)
    /// and says it did. Any other sign-in through a provider proves less,
    /// since the provider may answer from its own older session, and the
    /// session then has no time of sign-in, so that what needs a recent one
    /// asks for it.
    pub(crate) async fn create_session(&self, user: User, proved_now: bool) -> Result<SignIn> {
        let sign_in = self.new_session(user, proved_now, None)?;
        self.inner
            .store
            .insert_session(&sign_in.session)
            .await
            .map_err(db)?;
        self.signed_in(&sign_in).await?;
        Ok(sign_in)
    }

    /// A new session and its value, not stored yet. `not_after` is the end
    /// the provider set, if any.
    pub(crate) fn new_session(
        &self,
        user: User,
        proved_now: bool,
        not_after: Option<Millis>,
    ) -> Result<SignIn> {
        let now = self.now();
        let value = random_value()?;
        let session = Session {
            id: SessionId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            user_id: user.id,
            value_hash: openseat_secrets::token_hash(&value),
            expires_at: session_expiry(now, now, self.session_max(), not_after),
            last_seen_at: now,
            signed_in_at: proved_now.then_some(now),
            not_after,
        };
        Ok(SignIn {
            value,
            session,
            user,
        })
    }

    /// What follows the storing of a new session.
    pub(crate) async fn signed_in(&self, sign_in: &SignIn) -> Result<()> {
        // A session is started only for a person who proved who they are
        // just now: a sign-in in person, which following looks at (stage
        // 3a).
        self.inner
            .store
            .record_sign_in(sign_in.user.id, sign_in.session.created_at)
            .await
            .map_err(db)
    }

    /// The session with this cookie value and its user, if the session is
    /// not over and the account is enabled. Counts as a use of the session.
    pub(crate) async fn live_session(&self, value: &str) -> Result<Option<(Session, User)>> {
        self.live_session_touching(value, true).await
    }

    /// The same, and with `touch` false it does not count as use of the
    /// session: its last-seen time and its expiry stay as they are.
    pub(crate) async fn live_session_touching(
        &self,
        value: &str,
        touch: bool,
    ) -> Result<Option<(Session, User)>> {
        // Anything else cannot be a session value; do not hash a megabyte.
        if value.len() != 43 {
            return Ok(None);
        }
        let store = &self.inner.store;
        let now = self.now();
        let hash = openseat_secrets::token_hash(value);
        let Some(mut session) = store.session_by_hash(&hash).await.map_err(db)? else {
            return Ok(None);
        };
        if session.expires_at <= now {
            return Ok(None);
        }
        let user = store.user(session.user_id).await.map_err(db)?;
        let Some(user) = user.filter(|u| !u.disabled) else {
            return Ok(None);
        };
        if touch && now - session.last_seen_at >= TOUCH_INTERVAL {
            let expires_at = session_expiry(
                session.created_at,
                now,
                self.session_max(),
                session.not_after,
            );
            store
                .touch_session(session.id, now, expires_at)
                .await
                .map_err(db)?;
            session.last_seen_at = now;
            session.expires_at = expires_at;
        }
        Ok(Some((session, user)))
    }

    /// Ends a sign-in session and its content sessions.
    pub async fn sign_out(&self, session: SessionId) -> Result<()> {
        let store = &self.inner.store;
        let user = store.session(session).await.map_err(db)?.map(|s| s.user_id);
        store.delete_session(session).await.map_err(db)?;
        if let Some(user) = user {
            // The user's content sessions leave the cache with it; those of
            // other sign-in sessions are loaded again at their next use.
            self.inner.cache.invalidate_user(user);
            self.record(Event::new("session.ended", self.now()).actor(user, None));
        }
        Ok(())
    }

    /// Step 1, at an address of the space: the `state` for the state
    /// cookie and the address on the Hub host to send the browser to. The
    /// `state` names the address, so that the flow returns to it.
    pub fn begin_content_session(
        &self,
        at: Place,
        return_path: &ReturnPath,
    ) -> ContentSessionStart {
        let space_id = at.space_id;
        let mut path = return_path.as_str();
        // Returning to the Hub's own paths on the space host would loop.
        if path == RESERVED_PATH || path.starts_with("/.openseat/") {
            path = "/";
        }
        // The nonce only makes states differ; if the system gives no random
        // bytes, a fresh id still does that.
        let nonce = random_value().unwrap_or_else(|_| SessionId::new().to_string());
        let payload = format!(
            "{STATE_TAG}\n{nonce}\n{space_id}\n{}\n{}\n{path}",
            at.address_id,
            self.now()
        );
        let state = self
            .inner
            .signer
            .sign(SignPurpose::State, payload.as_bytes());
        let redirect = format!(
            "{}{AUTHORIZE_PATH}?space={space_id}&state={state}",
            self.inner.config.hub_origin
        );
        ContentSessionStart {
            state: StateValue::new(state),
            redirect: RedirectUrl::new(redirect),
        }
    }

    /// Verifies a `state`: the Hub signed it, for this space, not long ago,
    /// and its return path stays on the space's host.
    fn verify_state(&self, space_id: SpaceId, state: &StateValue) -> Option<State> {
        self.read_state(state)
            .filter(|verified| verified.space_id == space_id)
    }

    /// Verifies a `state` and tells which space it is for.
    fn read_state(&self, state: &StateValue) -> Option<State> {
        let payload = self
            .inner
            .signer
            .verify(SignPurpose::State, state.expose())?;
        let text = String::from_utf8(payload).ok()?;
        let mut parts = text.splitn(6, '\n');
        if parts.next()? != STATE_TAG {
            return None;
        }
        let _nonce = parts.next()?;
        let for_space: SpaceId = parts.next()?.parse().ok()?;
        let address_id: AddressId = parts.next()?.parse().ok()?;
        let issued_at: Millis = parts.next()?.parse().ok()?;
        let return_path = ReturnPath::new(parts.next()?)?.as_str().to_owned();
        let now = self.now();
        let current = issued_at <= now && now - issued_at < STATE_LIFE;
        current.then_some(State {
            space_id: for_space,
            address_id,
            issued_at,
            return_path,
        })
    }

    /// Step 2, on the Hub host: decides whether the signed-in user may open
    /// the space, and if so issues a one-time code bound to the sign-in
    /// session, the space, the address and the `state`. The redirect goes
    /// to the address the `state` names, which the Hub signed in step 1 and
    /// which must still be an address of this space; nothing else in the
    /// request can name another.
    ///
    /// `session_value` is the value of the sign-in session cookie, if the
    /// request had one. Fails with `request.invalid` for a `state` the Hub
    /// did not issue for this space, and `request.not_found` for an unknown
    /// space.
    pub async fn authorize(
        &self,
        session_value: Option<&str>,
        space_id: SpaceId,
        state: &StateValue,
    ) -> Result<Authorized> {
        let invalid = || {
            Error::new(
                ErrorCode::RequestInvalid,
                "The link is not valid or has expired. Open the space again.",
            )
        };
        let Some(verified) = self.verify_state(space_id, state) else {
            return Err(invalid());
        };
        let store = &self.inner.store;
        let Some(space) = store.space(space_id).await.map_err(db)? else {
            return Err(Error::new(
                ErrorCode::RequestNotFound,
                "The space does not exist.",
            ));
        };
        // An alias may have been removed, or given to another space,
        // since the browser left it.
        let address = store.address(verified.address_id).await.map_err(db)?;
        let Some(address) = address.filter(|a| a.space_id == space_id) else {
            return Err(invalid());
        };
        let live = match session_value {
            Some(value) => self.live_session(value).await?,
            None => None,
        };
        let Some((session, user)) = live else {
            return Ok(Authorized::SignInRequired);
        };
        let groups = store.list_groups_of_user(user.id).await.map_err(db)?;
        let rules = store.list_access_rules(space_id).await.map_err(db)?;
        let subject = Subject::new(
            user.id,
            user.role,
            groups.iter().map(|g| g.id).collect(),
            self.roles()?,
        );
        if !access::space_permissions(&subject, &SpaceAccess::of(&space, &rules))
            .contains(Perm::SpaceOpen)
        {
            return Ok(Authorized::Denied);
        }

        let now = self.now();
        let code = random_value()?;
        let row = CodeRow {
            id: AuthCodeId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            code_hash: openseat_secrets::token_hash(&code),
            state_hash: openseat_secrets::token_hash(state.expose()),
            session_id: session.id,
            space_id,
            address_id: Some(address.id),
            expires_at: now + CODE_LIFE,
            used_at: None,
        };
        store.insert_auth_code(&row).await.map_err(db)?;
        // A custom domain is a host of its own, in `host` mode too: its
        // session is for that address, and the code comes back in the
        // redirect as on a space's own host.
        if self
            .inner
            .config
            .space_origins
            .addressing
            .host_wide(address.kind)
        {
            return Ok(Authorized::Post {
                action: RedirectUrl::new(format!(
                    "{}{CALLBACK_PATH}",
                    self.inner
                        .config
                        .space_origins
                        .origin(&address.value, address.kind)
                )),
                code: AuthCode::new(code),
                state: state.clone(),
            });
        }
        // The code and the state are base64url with a dot: safe in a query.
        Ok(Authorized::Redirect(RedirectUrl::new(format!(
            "{}{CALLBACK_PATH}?code={code}&state={}",
            self.inner
                .config
                .space_origins
                .base(&address.value, address.kind),
            state.expose()
        ))))
    }

    /// Step 3, at the address of the space: exchanges the code for a
    /// content session. `state` is the value of the state cookie. The code
    /// is used up by the first call, whatever that call's outcome. Fails
    /// with `auth.forbidden` when the code is unknown, used, expired, or
    /// was issued for another space, another address or another `state`.
    ///
    /// The session is good at this address only. In `host` mode no session
    /// is made here: there the code arrives by
    /// [`Auth::finish_host_session`] and nowhere else.
    pub async fn finish_content_session(
        &self,
        at: Place,
        code: &AuthCode,
        state: &StateValue,
    ) -> Result<ContentSessionGrant> {
        let store = &self.inner.store;
        let now = self.now();
        let space_id = at.space_id;
        let verified = self.verify_state(space_id, state);
        let used = if code.expose().len() == 43 {
            let hash = openseat_secrets::token_hash(code.expose());
            store.use_auth_code(&hash, now).await.map_err(db)?
        } else {
            None
        };
        // In `host` mode only a custom domain takes the code here: every
        // other address there takes it at the root of the content host.
        if self.inner.config.space_origins.host_wide_sessions() {
            let address = store.address(at.address_id).await.map_err(db)?;
            if !address.is_some_and(|a| a.kind == AddressKind::Domain && a.space_id == space_id) {
                return Err(flow_refused());
            }
        }
        let (Some(verified), Some(used)) = (verified, used) else {
            return Err(flow_refused());
        };
        let bound = used.space_id == space_id
            && verified.space_id == used.space_id
            && verified.address_id == at.address_id
            && used.address_id == Some(at.address_id)
            && verified.issued_at <= used.created_at
            && openseat_secrets::token_hash_matches(state.expose(), &used.state_hash);
        let Some(return_path) = ReturnPath::new(&verified.return_path).filter(|_| bound) else {
            return Err(flow_refused());
        };
        // The sign-in session must still be there: signing out in the
        // minute between the two steps ends the flow.
        let session = store.session(used.session_id).await.map_err(db)?;
        let Some(session) = session.filter(|s| s.expires_at > now) else {
            return Err(flow_refused());
        };

        let value = random_value()?;
        let content_session = ContentSession {
            id: ContentSessionId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            session_id: session.id,
            at: Some(SessionAddress {
                space_id,
                address_id: at.address_id,
            }),
            value_hash: openseat_secrets::token_hash(&value),
            // It cannot outlive its sign-in session, and ends with it.
            expires_at: content_session_end(&session, self.session_max()),
        };
        store
            .insert_content_session(&content_session)
            .await
            .map_err(db)?;
        Ok(ContentSessionGrant {
            session: ContentSessionValue::new(value),
            return_path,
        })
    }

    /// Step 3 in `host` mode, at the root of the content host: exchanges
    /// the code for the one content session of that host. The space and
    /// the address are those the signed `state` names. The code is used up
    /// by the first call, whatever that call's outcome.
    ///
    /// Why the code is posted and is never in an address. In `host` mode
    /// every space shares one browser origin, and the session made here is
    /// good at every address of it. A publisher's page there could start a
    /// flow on a machine of its own, send the viewer's browser to the Hub
    /// with that flow's `state`, and so have the Hub issue a code for the
    /// viewer. Were the code in the address of the callback, the page
    /// could read it: from a worker registered over the callback's path,
    /// or from the error page a browser shows at that address when the
    /// request is made to fail before the Hub sees it (cookies large
    /// enough do that). With the code and its own `state` the publisher
    /// would then hold the viewer's session outside the browser.
    ///
    /// So the Hub's own page posts the code in a form. A page of another
    /// origin cannot read the Hub's page, and nothing on the content host
    /// can read the body of a navigation to a path no worker covers: the
    /// callback is at the root, outside every space's prefix, and
    /// `Service-Worker-Allowed` is removed from every application's
    /// answer. A request that fails before it arrives leaves the code
    /// unseen and unused; it expires within a minute. The proxy takes the
    /// form only from the Hub's origin, so nobody else can make a browser
    /// redeem a code, and the Hub's page holds only the code of the
    /// browser's own sign-in session. The session's value goes to the
    /// browser in an `HttpOnly` cookie and is never sent to an application.
    pub async fn finish_host_session(
        &self,
        code: &AuthCode,
        state: &StateValue,
    ) -> Result<HostSessionGrant> {
        let store = &self.inner.store;
        let now = self.now();
        let verified = self.read_state(state);
        let used = if code.expose().len() == 43 {
            let hash = openseat_secrets::token_hash(code.expose());
            store.use_auth_code(&hash, now).await.map_err(db)?
        } else {
            None
        };
        if !self.inner.config.space_origins.host_wide_sessions() {
            return Err(flow_refused());
        }
        let (Some(verified), Some(used)) = (verified, used) else {
            return Err(flow_refused());
        };
        let bound = used.space_id == verified.space_id
            && used.address_id == Some(verified.address_id)
            && verified.issued_at <= used.created_at
            && openseat_secrets::token_hash_matches(state.expose(), &used.state_hash);
        let Some(return_path) = ReturnPath::new(&verified.return_path).filter(|_| bound) else {
            return Err(flow_refused());
        };
        // The address may have been removed, or given to another space,
        // in the minute since the code was issued.
        let address = store.address(verified.address_id).await.map_err(db)?;
        // A custom domain is not on the content host, and its session is
        // for it alone.
        let Some(address) =
            address.filter(|a| a.space_id == verified.space_id && a.kind != AddressKind::Domain)
        else {
            return Err(flow_refused());
        };
        let session = store.session(used.session_id).await.map_err(db)?;
        let Some(session) = session.filter(|s| s.expires_at > now) else {
            return Err(flow_refused());
        };

        let value = random_value()?;
        let content_session = ContentSession {
            id: ContentSessionId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            session_id: session.id,
            // Good at every address of the host; access is decided for
            // each space on each request.
            at: None,
            value_hash: openseat_secrets::token_hash(&value),
            expires_at: content_session_end(&session, self.session_max()),
        };
        store
            .insert_content_session(&content_session)
            .await
            .map_err(db)?;
        let front = format!(
            "{}/",
            self.inner
                .config
                .space_origins
                .addressing
                .base_path(address.value.as_str(), address.kind)
        );
        Ok(HostSessionGrant {
            session: ContentSessionValue::new(value),
            front,
            return_path,
        })
    }
}

#[cfg(test)]
mod sessions_page_tests {
    use crate::testing::{T0, addr, hub};
    use crate::{Principal, testing::Hub};
    use openseat_store::model::DeviceCodeId;
    use openseat_store::model::{DeviceCode, DeviceCodeState, ServerRole, Token, User};
    use openseat_store::repo::{ProviderRepo, SessionRepo, TokenRepo};
    use openseat_types::ErrorCode;
    use openseat_types::api::tokens::TokenForm;
    use openseat_types::id::{SessionId, TokenId};

    #[tokio::test]
    async fn session_forms_are_bound_to_the_browser_and_the_owner() {
        let hub = hub().await;
        let user = hub.user("reader", ServerRole::Publisher).await;
        let other = hub.user("another", ServerRole::Publisher).await;
        let first = hub.principal(&user).await;
        let second = hub.principal(&user).await;
        let outsider = hub.principal(&other).await;
        let token = hub.auth.sessions_form_token(&first).unwrap();
        assert!(hub.auth.check_sessions_form(&first, &token).is_ok());
        assert!(hub.auth.check_sessions_form(&second, &token).is_err());
        assert!(hub.auth.check_sessions_form(&outsider, &token).is_err());
        assert!(hub.auth.check_sessions_form(&first, "forged").is_err());
        assert_eq!(hub.auth.own_sessions(&first).await.unwrap().len(), 2);
        let target = outsider.session.unwrap();
        let refused = hub
            .auth
            .sign_out_own_session(&first, target)
            .await
            .unwrap_err();
        let unknown = hub
            .auth
            .sign_out_own_session(&first, SessionId::new())
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::RequestNotFound);
        assert_eq!(
            (refused.code, &refused.message),
            (unknown.code, &unknown.message)
        );
        assert!(hub.store.session(target).await.unwrap().is_some());
        let target = second.session.unwrap();
        hub.auth.sign_out_own_session(&first, target).await.unwrap();
        assert!(hub.store.session(target).await.unwrap().is_none());
        assert!(
            hub.store
                .session(first.session.unwrap())
                .await
                .unwrap()
                .is_some()
        );
    }

    async fn approval(hub: &Hub, user: &User, n: u32) -> DeviceCodeId {
        let code = DeviceCode {
            id: DeviceCodeId::new(),
            created_at: T0,
            updated_at: T0,
            revision: 1,
            device_code_hash: format!("device-{n}"),
            user_code_hash: format!("user-{n}"),
            label: "laptop".to_owned(),
            client_addr: addr("192.0.2.9"),
            client_net: "192.0.2.9".to_owned(),
            client_prefix: "192.0.2.0/24".to_owned(),
            scopes: vec!["read".to_owned()],
            user_id: None,
            state: DeviceCodeState::Pending,
            last_polled_at: None,
            decided_at: None,
            fresh: false,
            signed_in_at: None,
            expires_at: T0 + 600_000,
        };
        hub.store.insert_device_code(&code).await.unwrap();
        hub.store
            .decide_device_code(code.id, user.id, Some(&code.scopes), None, T0 + 1)
            .await
            .unwrap()
            .unwrap();
        code.id
    }

    async fn connect_token(hub: &Hub, user: &User, n: u32) -> TokenId {
        let token = Token {
            id: TokenId::new(),
            created_at: T0,
            updated_at: T0,
            revision: 1,
            user_id: user.id,
            hash: format!("connect-{n}"),
            scopes: vec!["deploy".to_owned()],
            expires_at: T0 + 86_400_000,
            last_used_at: None,
            label: "rstudio".to_owned(),
            interactive: false,
            signed_in_at: None,
            form: TokenForm::Connect,
        };
        hub.store.insert_token(&token).await.unwrap();
        token.id
    }

    async fn state_of(hub: &Hub, id: DeviceCodeId) -> Option<DeviceCodeState> {
        hub.store.device_code(id).await.unwrap().map(|c| c.state)
    }

    async fn setup(hub: &Hub) -> (Principal, Principal, DeviceCodeId, DeviceCodeId, TokenId) {
        let user = hub.user("owner", ServerRole::Publisher).await;
        let other = hub.user("neighbour", ServerRole::Publisher).await;
        let here = hub.principal(&user).await;
        let there = hub.principal(&user).await;
        let mine = approval(hub, &user, 1).await;
        let theirs = approval(hub, &other, 2).await;
        let connect = connect_token(hub, &user, 1).await;
        (here, there, mine, theirs, connect)
    }

    #[tokio::test]
    async fn ending_one_session_ends_the_unclaimed_approvals_and_keeps_connect_tokens() {
        let hub = hub().await;
        let (here, there, mine, theirs, connect) = setup(&hub).await;
        hub.auth
            .sign_out_own_session(&here, there.session.unwrap())
            .await
            .unwrap();
        assert_eq!(state_of(&hub, mine).await, None);
        assert_eq!(
            state_of(&hub, theirs).await,
            Some(DeviceCodeState::Approved)
        );
        assert!(hub.store.token(connect).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn ending_all_the_others_ends_the_unclaimed_approvals_and_keeps_connect_tokens() {
        let hub = hub().await;
        let (here, there, mine, theirs, connect) = setup(&hub).await;
        hub.auth.sign_out_other_sessions(&here).await.unwrap();
        assert!(
            hub.store
                .session(there.session.unwrap())
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            hub.store
                .session(here.session.unwrap())
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(state_of(&hub, mine).await, None);
        assert_eq!(
            state_of(&hub, theirs).await,
            Some(DeviceCodeState::Approved)
        );
        assert!(hub.store.token(connect).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_password_change_ends_the_unclaimed_approvals() {
        let hub = hub().await;
        let (here, _there, mine, theirs, _connect) = setup(&hub).await;
        hub.auth
            .change_password(
                here.user.id,
                crate::testing::PASSWORD,
                "another long password",
                here.session,
                addr("192.0.2.1"),
            )
            .await
            .unwrap();
        assert_eq!(state_of(&hub, mine).await, None);
        assert!(matches!(
            hub.store
                .poll_device_code("device-1", T0 + 2, 0)
                .await
                .unwrap(),
            openseat_store::model::DevicePoll::Unknown
        ));
        assert_eq!(
            state_of(&hub, theirs).await,
            Some(DeviceCodeState::Approved)
        );
    }

    #[tokio::test]
    async fn a_refused_end_changes_nothing() {
        let hub = hub().await;
        let (here, _there, mine, _theirs, _connect) = setup(&hub).await;
        let stranger = hub.user("stranger", ServerRole::Publisher).await;
        let stranger = hub.principal(&stranger).await;
        assert!(
            hub.auth
                .sign_out_own_session(&here, stranger.session.unwrap())
                .await
                .is_err()
        );
        assert_eq!(state_of(&hub, mine).await, Some(DeviceCodeState::Approved));
    }
}
