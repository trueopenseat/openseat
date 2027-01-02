//! The CLI's sign-in through the browser: the device authorisation grant
//! of RFC 8628, with the Hub as its own authorisation server.
//!
//! The grant cannot prove that the person who approves in the browser is
//! at the machine that asked. So the page shows what is asking, only
//! Approve grants anything, and the `admin` scope needs a fresh sign-in by
//! a user who holds a server permission (AC-33).
//!
//! The token counts as a recent sign-in (B14) only when the approval
//! proved one: a password typed again or a forced sign-in at the provider,
//! as the `admin` scope and `openseat login --fresh` ask for, or a session
//! whose own sign-in was within the last 15 minutes. Its sign-in time is
//! then that proof's time; otherwise it has none.

use crate::accounts::ProviderStart;
use crate::flow::Reauthentication;
use crate::limit::{client_net, client_prefix, counted_addr};
use crate::local::{FREE_FAILURES, POLICY, delay_after, throttled};
use crate::pam::Transport;
use crate::provider::{External, ExternalIdentity};
use crate::token::{DEFAULT_TOKEN_LIFE, token_detail};
use crate::{Auth, MINUTE, Principal, SECOND, db, random_value};
use openseat_store::model::{
    DeviceCode, DeviceCodeId, DeviceCodeState, DevicePoll, DeviceStart, DeviceStartLimit,
    LoginAttempt, LoginReservation, Millis, User,
};
use openseat_store::repo::{Store, StoreError};
use openseat_types::api::Timestamp;
use openseat_types::api::device::{
    DevicePollError, DeviceRequest, DeviceResponse, DeviceTokenResponse, EXPIRES_IN_SECONDS,
    INTERVAL_SECONDS, USER_CODE_LEN, VERIFICATION_PATH, display_user_code, normalize_user_code,
};
use openseat_types::api::tokens::TokenScope;
use openseat_types::config::ProviderKind;
use openseat_types::event::Event;
use openseat_types::{Error, ErrorCode, Result};
use serde_json::json;
use std::net::IpAddr;
use std::sync::Mutex;

/// How long both codes can be used.
pub const DEVICE_CODE_LIFE: Millis = EXPIRES_IN_SECONDS as Millis * SECOND;
/// The fewest milliseconds between two polls.
pub const POLL_INTERVAL: Millis = INTERVAL_SECONDS as Millis * SECOND;
/// One client address may start this many sign-ins within
/// [`START_WINDOW`]. An IPv6 address is counted with its /64 network.
pub const STARTS_PER_WINDOW: u64 = 10;
pub const START_WINDOW: Millis = 10 * MINUTE;
/// The most device codes one client address may have waiting for a
/// decision at one time, counted like the starts.
pub const MAX_PENDING_PER_NET: u64 = 10;
/// The most device codes the addresses of one wider network, a /24 of
/// IPv4 or a /48 of IPv6, may have waiting at one time together.
pub const MAX_PENDING_PER_PREFIX: u64 = 100;
/// The most device codes of all clients that may wait for a decision at
/// one time. A code waits ten minutes at most. A start beyond this is
/// not refused at first: the oldest waiting code of the wider network
/// that has the most waiting expires for it, so that many addresses in
/// one hand cannot keep everyone else from signing in.
pub const MAX_PENDING: u64 = 10_000;
/// The most waiting codes that may expire in one minute to make room.
/// Beyond it a start is refused with `auth.throttled` until the minute
/// has passed: whoever fills every place again and again then holds up
/// new sign-ins for a while, but cannot expire everyone's codes at once.
pub const EVICTIONS_PER_MINUTE: u64 = 60;
/// How long the start of a sign-in is told to wait when no place can be
/// made for its code.
const BUSY_RETRY_SECONDS: i64 = 60;
/// A sign-in again at the provider counts for this long.
pub const FRESH_SIGN_IN: Millis = 5 * MINUTE;
/// The most scopes one request may ask for.
const MAX_SCOPES: usize = 32;
/// The letters and digits of a user code: none that look alike.
const USER_CODE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// How the user who is looking at a request approves it (DB-17, DB-23).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdminGrant {
    /// The request asks for neither the `admin` scope nor a recent
    /// sign-in, and the session began at most five minutes ago: Approve
    /// needs nothing more.
    SessionRecent,
    /// As above, but the session is older and the account has no password
    /// the Hub may check: the person signs out and in again, then
    /// approves.
    SignInAgain,
    /// The user cannot grant it: they hold no server permission, or the Hub
    /// has no way to see them sign in again (an account whose only way
    /// to sign in is an `oauth2` provider, or a provider the operator has
    /// not set `fresh_sign_in` on).
    NotAllowed,
    /// With the account's local password, typed again.
    Password,
    /// By signing in again at the provider of this name.
    Provider(String),
    /// With the password of the host account of this name, typed again
    /// (stage 3c): the account's only way to sign in again.
    HostPassword(String),
}

/// What the approval page shows about a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceRequestView {
    /// The user code, normalised: the page sends it back with the decision.
    pub user_code: String,
    /// What the requester said it is. It is the requester's own claim.
    pub label: String,
    /// The address the request came from.
    pub client_addr: IpAddr,
    pub scopes: Vec<TokenScope>,
    /// The requester asked for a recent sign-in (`openseat login --fresh`).
    pub fresh: bool,
    /// How the approval proves the person again, for the `admin` scope or
    /// for `fresh`.
    pub admin: AdminGrant,
}

/// A device code that was approved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Approved {
    pub label: String,
    pub scopes: Vec<TokenScope>,
}

/// What became of a decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceDecision {
    Approved(Approved),
    Denied,
    /// The user must sign in again at their provider first; the approval
    /// follows when they come back.
    SignInAgain(ProviderStart),
}

fn wrong_code() -> Error {
    Error::new(
        ErrorCode::RequestInvalid,
        "No sign-in is waiting for this code. Check the code in the terminal; it is valid for \
         ten minutes. Run `openseat login` again for a new one.",
    )
}

/// The name a user's wrong codes are counted under. Not a user name:
/// those have no `:`.
fn wrong_codes_of(actor: &Principal) -> String {
    format!("device:{}", actor.user.id)
}

fn parse_scopes(stored: &[String]) -> Vec<TokenScope> {
    stored.iter().filter_map(|s| s.parse().ok()).collect()
}

/// What the cap on waiting codes has done: the codes it made expire in
/// the current minute, which [`EVICTIONS_PER_MINUTE`] bounds, and what it
/// did since it was last reported in the event `device.pending_full`.
/// Kept in memory, like the limit on starts.
#[derive(Default)]
pub(crate) struct Evictions {
    state: Mutex<EvictionState>,
}

#[derive(Default)]
struct EvictionState {
    /// The start of the current minute, and the codes expired in it.
    minute: Millis,
    in_minute: u64,
    /// Codes expired, and starts refused, that no event reported yet.
    evicted: u64,
    refused: u64,
    reported_at: Option<Millis>,
}

impl Evictions {
    fn state(&self) -> std::sync::MutexGuard<'_, EvictionState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether a waiting code may expire now to make room for another.
    pub(crate) fn may_evict(&self, now: Millis) -> bool {
        let mut state = self.state();
        if now < state.minute || now - state.minute >= MINUTE {
            state.minute = now;
            state.in_minute = 0;
        }
        state.in_minute < EVICTIONS_PER_MINUTE
    }

    /// Counts what one start did. Returns the codes expired and the
    /// starts refused since the last report when a report is due: at
    /// most one a minute. What happens after a report is told in the next.
    pub(crate) fn note(&self, now: Millis, evicted: u64, refused: u64) -> Option<(u64, u64)> {
        let mut state = self.state();
        state.in_minute = state.in_minute.saturating_add(evicted);
        state.evicted = state.evicted.saturating_add(evicted);
        state.refused = state.refused.saturating_add(refused);
        match state.reported_at {
            Some(at) if now >= at && now - at < MINUTE => None,
            _ => {
                state.reported_at = Some(now);
                Some((
                    std::mem::take(&mut state.evicted),
                    std::mem::take(&mut state.refused),
                ))
            }
        }
    }
}

fn new_user_code() -> Result<String> {
    let mut bytes = [0u8; USER_CODE_LEN];
    getrandom::fill(&mut bytes).map_err(crate::internal)?;
    // 32 letters and digits: each byte's low five bits choose one, evenly.
    Ok(bytes
        .iter()
        .map(|b| USER_CODE_ALPHABET[usize::from(b & 31)] as char)
        .collect())
}

impl<S: Store + Clone + 'static> Auth<S> {
    /// `POST /auth/device`: a device code for the CLI and a user code for
    /// the person. Limited in rate per client address.
    pub async fn device_start(
        &self,
        request: &DeviceRequest,
        client_addr: IpAddr,
    ) -> Result<DeviceResponse> {
        let store = &self.inner.store;
        let now = self.now();
        let label = crate::token::clean_label(&request.label, "openseat login");
        let mut scopes = match &request.scopes {
            None => vec![TokenScope::Read, TokenScope::DEPLOY, TokenScope::RUN],
            Some(asked) if asked.is_empty() || asked.len() > MAX_SCOPES => {
                return Err(Error::new(
                    ErrorCode::RequestInvalid,
                    "Ask for at least one scope, or leave `scopes` out for `read`, `deploy` \
                     and `run`.",
                ));
            }
            Some(asked) => asked.clone(),
        };
        scopes.sort();
        scopes.dedup();
        let device_code = random_value()?;
        // Two user codes that are the same are unlikely, not impossible.
        for _ in 0..4 {
            let user_code = new_user_code()?;
            let row = DeviceCode {
                id: DeviceCodeId::new(),
                created_at: now,
                updated_at: now,
                revision: 1,
                device_code_hash: openseat_secrets::token_hash(&device_code),
                user_code_hash: openseat_secrets::token_hash(&user_code),
                label: label.clone(),
                client_addr,
                client_net: client_net(client_addr),
                client_prefix: client_prefix(client_addr),
                scopes: scopes.iter().map(ToString::to_string).collect(),
                user_id: None,
                state: DeviceCodeState::Pending,
                last_polled_at: None,
                decided_at: None,
                fresh: request.fresh,
                signed_in_at: None,
                expires_at: now + DEVICE_CODE_LIFE,
            };
            let limit = DeviceStartLimit {
                since: now - START_WINDOW,
                max_from_net: STARTS_PER_WINDOW,
                max_pending_from_net: MAX_PENDING_PER_NET,
                max_pending_from_prefix: MAX_PENDING_PER_PREFIX,
                max_pending: MAX_PENDING,
                may_evict: self.inner.evictions.may_evict(now),
            };
            match store.start_device_code(&row, now, limit).await {
                Ok(DeviceStart::TooManyFromNet) => {
                    let seconds = START_WINDOW / SECOND;
                    return Err(Error::new(
                        ErrorCode::AuthThrottled,
                        format!(
                            "Too many sign-ins were started from your address. Wait up to \
                             {seconds} seconds and try again."
                        ),
                    )
                    .with_detail(json!({ "retry_after_seconds": seconds })));
                }
                Ok(DeviceStart::Busy) => {
                    self.report_full(now, 0, 1);
                    return Err(Error::new(
                        ErrorCode::AuthThrottled,
                        format!(
                            "Too many sign-ins are waiting on this server. Wait \
                             {BUSY_RETRY_SECONDS} seconds and try again."
                        ),
                    )
                    .with_detail(json!({ "retry_after_seconds": BUSY_RETRY_SECONDS })));
                }
                Ok(DeviceStart::Stored { evicted }) => {
                    if evicted > 0 {
                        self.report_full(now, evicted, 0);
                    }
                    return Ok(DeviceResponse {
                        device_code,
                        user_code: display_user_code(&user_code),
                        verification_uri: format!(
                            "{}{VERIFICATION_PATH}",
                            self.inner.config.hub_origin
                        ),
                        expires_in: EXPIRES_IN_SECONDS,
                        interval: INTERVAL_SECONDS,
                    });
                }
                Err(StoreError::NameTaken) => {}
                Err(other) => return Err(db(other)),
            }
        }
        Err(crate::internal("no unused user code was found"))
    }

    /// Counts what the cap on waiting codes did, and records the event
    /// `device.pending_full` when one is due.
    fn report_full(&self, now: Millis, evicted: u64, refused: u64) {
        if let Some((evicted, refused)) = self.inner.evictions.note(now, evicted, refused) {
            let mut event = Event::new("device.pending_full", now);
            event.detail = json!({
                "evicted": evicted,
                "refused": refused,
                "max_pending": MAX_PENDING,
            });
            self.record(event);
        }
    }

    /// The pending request a signed-in user's typed code names, and the
    /// name under which the user's wrong codes are counted.
    ///
    /// Wrong codes are counted per user and client address, an IPv6
    /// address with its /64 network; after five
    /// the user must wait, with the growing delay of failed sign-ins. A
    /// right code is not counted, and does not clear the count either:
    /// looking a request up does not use it up, so a user with one right
    /// code could otherwise guess at others for ever. A decision does not
    /// clear it either: a user can start a sign-in of their own and
    /// decide it as often as they like, and each decision would buy five
    /// more guesses at the codes of others. The count is forgotten an
    /// hour after its last delay has passed, as for failed passwords.
    async fn pending_device_code(
        &self,
        actor: &Principal,
        typed: &str,
        client_addr: IpAddr,
    ) -> Result<(String, DeviceCode)> {
        if actor.session.is_none() {
            return Err(Error::new(
                ErrorCode::AuthForbidden,
                "A sign-in from the CLI is approved in the browser, by a signed-in user.",
            ));
        }
        let store = &self.inner.store;
        let now = self.now();
        let counted_as = wrong_codes_of(actor);
        // Counted before the look-up, so that of many tries at one moment
        // no more pass than one after the other would.
        let reserved = store
            .reserve_login_attempt(&counted_as, counted_addr(client_addr), now, POLICY)
            .await
            .map_err(db)?;
        let attempt = match reserved {
            LoginReservation::Allowed(attempt) => attempt,
            LoginReservation::Refused(attempt) => {
                return Err(throttled(attempt.next_allowed_at - now));
            }
        };
        let found = match normalize_user_code(typed) {
            Some(code) => store
                .device_code_by_user_code(&openseat_secrets::token_hash(&code))
                .await
                .map_err(db)?
                .filter(|row| row.state == DeviceCodeState::Pending && row.expires_at > now)
                .map(|row| (code, row)),
            None => None,
        };
        match found {
            Some(found) => {
                // Give the one count back. If another try changed the
                // row meanwhile, it stays counted: that errs on the side
                // of the delay.
                let back = LoginAttempt {
                    failures: attempt.failures.saturating_sub(1),
                    next_allowed_at: now,
                    updated_at: now,
                    ..attempt
                };
                match store.put_login_attempt(&back).await {
                    Ok(_) | Err(StoreError::Conflict) => {}
                    Err(other) => return Err(db(other)),
                }
                Ok(found)
            }
            None => {
                let mut event = self.event_by("device.wrong_code", actor);
                event.source_addr = Some(client_addr);
                self.record(event);
                if attempt.failures > FREE_FAILURES {
                    return Err(throttled(delay_after(attempt.failures)));
                }
                Err(wrong_code())
            }
        }
    }

    async fn admin_grant(
        &self,
        actor: &Principal,
        scopes: &[TokenScope],
        fresh: bool,
    ) -> Result<AdminGrant> {
        let user = &actor.user;
        let admin = scopes.contains(&TokenScope::Admin);
        if !admin && !fresh {
            // Every other approval: a session that began at most five
            // minutes ago, or the password typed again.
            if actor.has_recent_session(self.now()) {
                return Ok(AdminGrant::SessionRecent);
            }
            if self.local_password_usable(user) {
                return Ok(AdminGrant::Password);
            }
            return Ok(match self.host_identity_of(user).await? {
                Some((_, name)) => AdminGrant::HostPassword(name),
                None => AdminGrant::SignInAgain,
            });
        }
        if admin && !self.user_may_ask_admin(user).await? {
            return Ok(AdminGrant::NotAllowed);
        }
        if self.local_password_usable(user) {
            return Ok(AdminGrant::Password);
        }
        if let Some(provider) = self.reauthentication_provider(user).await? {
            return Ok(AdminGrant::Provider(provider.config.name.clone()));
        }
        Ok(match self.host_identity_of(user).await? {
            Some((_, name)) => AdminGrant::HostPassword(name),
            None => AdminGrant::NotAllowed,
        })
    }

    /// What the approval page shows for the code the user typed.
    pub async fn device_request(
        &self,
        actor: &Principal,
        typed: &str,
        client_addr: IpAddr,
    ) -> Result<DeviceRequestView> {
        let (user_code, row) = self.pending_device_code(actor, typed, client_addr).await?;
        let scopes = parse_scopes(&row.scopes);
        Ok(DeviceRequestView {
            user_code,
            label: row.label,
            client_addr: row.client_addr,
            admin: self.admin_grant(actor, &scopes, row.fresh).await?,
            fresh: row.fresh,
            scopes,
        })
    }

    /// The decision of the signed-in user about the request their code
    /// names. Only `approve` grants anything. For a request with the
    /// `admin` scope, `password` is the account's local password, typed
    /// again; an account without one is sent to its provider.
    ///
    /// A host password typed again is taken only on a request that may
    /// carry one ([`Transport`]); this form, which does not say how the
    /// request came, refuses it. The page calls
    /// [`Auth::device_decide_over`].
    pub async fn device_decide(
        &self,
        actor: &Principal,
        typed: &str,
        approve: bool,
        password: Option<&str>,
        client_addr: IpAddr,
    ) -> Result<DeviceDecision> {
        self.device_decide_over(
            actor,
            typed,
            approve,
            password,
            client_addr,
            Transport::Plain,
        )
        .await
    }

    /// [`Auth::device_decide`] for a request that reached the Hub as
    /// `transport` says.
    pub async fn device_decide_over(
        &self,
        actor: &Principal,
        typed: &str,
        approve: bool,
        password: Option<&str>,
        client_addr: IpAddr,
        transport: Transport,
    ) -> Result<DeviceDecision> {
        let (user_code, row) = self.pending_device_code(actor, typed, client_addr).await?;
        let store = &self.inner.store;
        let now = self.now();
        let gone = || {
            Error::new(
                ErrorCode::RequestInvalid,
                "This sign-in was decided already or has expired. Run `openseat login` again.",
            )
        };
        if !approve {
            let denied = store
                .decide_device_code(row.id, actor.user.id, None, None, now)
                .await
                .map_err(db)?;
            if denied.is_none() {
                return Err(gone());
            }
            let mut event = self.event_by("device.denied", actor);
            event.source_addr = Some(client_addr);
            event.detail = json!({ "label": row.label, "from": row.client_addr.to_string() });
            self.record(event);
            return Ok(DeviceDecision::Denied);
        }
        let scopes = parse_scopes(&row.scopes);
        let admin = scopes.contains(&TokenScope::Admin);
        let what = if admin {
            "grant the `admin` scope"
        } else if row.fresh {
            "approve a request for a recent sign-in"
        } else {
            "approve this sign-in"
        };
        // The approver's recent sign-in, which the token takes as its own:
        // the password typed below, or else the session's own sign-in, if
        // it recorded one (a session from an ordinary sign-in through a
        // provider has none, see `Auth::create_session`).
        let signed_in_at = match self.admin_grant(actor, &scopes, row.fresh).await? {
            AdminGrant::SessionRecent => actor.session_signed_in_at,
            AdminGrant::SignInAgain => {
                return Err(Error::new(
                    ErrorCode::AuthRecentSigninRequired,
                    "Your sign-in is more than five minutes old, and this account has no \
                     password the Hub can check. Sign out and sign in again, then approve.",
                ));
            }
            AdminGrant::NotAllowed if admin => {
                return Err(Error::new(
                    ErrorCode::AuthForbidden,
                    "This request asks for the `admin` scope, which your account cannot grant \
                     here: it needs a server permission, and a password the Hub can check or a \
                     provider the operator set `fresh_sign_in = true` on. Deny it, and sign in \
                     from the CLI without `--admin`.",
                ));
            }
            AdminGrant::NotAllowed => {
                return Err(Error::new(
                    ErrorCode::AuthForbidden,
                    "This request asks for a recent sign-in, which your account cannot prove \
                     here: its provider cannot say when you signed in, or the operator has \
                     not set `fresh_sign_in = true` on it. Deny it, and sign in from the CLI \
                     without `--fresh`.",
                ));
            }
            AdminGrant::Password => {
                let Some(password) = password.filter(|p| !p.is_empty()) else {
                    return Err(Error::new(
                        ErrorCode::AuthInvalidCredentials,
                        format!("Type your password again to {what}."),
                    ));
                };
                self.check_password(&actor.user.name, password, client_addr)
                    .await?;
                Some(now)
            }
            AdminGrant::HostPassword(_) => {
                let Some(password) = password.filter(|p| !p.is_empty()) else {
                    return Err(Error::new(
                        ErrorCode::AuthInvalidCredentials,
                        format!("Type the password of your host account again to {what}."),
                    ));
                };
                self.check_host_password_again(
                    &actor.user,
                    password,
                    client_addr,
                    transport,
                    actor.session,
                )
                .await?;
                Some(now)
            }
            AdminGrant::Provider(_) => {
                let back = format!("{VERIFICATION_PATH}?user_code={user_code}");
                let start = self
                    .begin_reauthentication(&actor.user, row.id.to_string(), &back, client_addr)
                    .await?;
                return Ok(DeviceDecision::SignInAgain(start));
            }
        };
        let approved = self
            .approve_device_code(
                &row,
                actor.user.id,
                &actor.user.name,
                signed_in_at,
                client_addr,
            )
            .await?;
        let approved = approved.ok_or_else(gone)?;
        Ok(DeviceDecision::Approved(approved))
    }

    async fn approve_device_code(
        &self,
        row: &DeviceCode,
        user: openseat_types::id::UserId,
        user_name: &str,
        signed_in_at: Option<Millis>,
        client_addr: IpAddr,
    ) -> Result<Option<Approved>> {
        let now = self.now();
        let decided = self
            .inner
            .store
            .decide_device_code(row.id, user, Some(&row.scopes), signed_in_at, now)
            .await
            .map_err(db)?;
        let Some(decided) = decided else {
            return Ok(None);
        };
        let mut event = Event::new("device.approved", now).actor(user, Some(client_addr));
        event.detail = json!({
            "user": user_name, "label": decided.label,
            "from": decided.client_addr.to_string(), "scopes": decided.scopes,
            "recent_sign_in": decided.signed_in_at.is_some(),
        });
        self.record(event);
        Ok(Some(Approved {
            label: decided.label,
            scopes: parse_scopes(&decided.scopes),
        }))
    }

    /// What both ends of a sign-in again at a provider check, for a device
    /// code and for a review: the provider can say when the person signed
    /// in and the operator set `fresh_sign_in` on it (looked at again now,
    /// it may have been turned off since), the provider signed the person
    /// in just now, and it signed in the account that asked, who is the
    /// one in the browser. Gives that account and the time of the sign-in.
    /// `again_from` says where to start again in the refusals.
    pub(crate) async fn checked_reauthentication(
        &self,
        provider: &External,
        identity: &ExternalIdentity,
        reauth: &Reauthentication,
        signed_in: Option<User>,
        again_from: &str,
    ) -> Result<(User, Option<Millis>)> {
        let refused = |why: &str| Error::new(ErrorCode::AuthForbidden, why.to_owned());
        if !matches!(
            provider.config.kind,
            ProviderKind::Oidc | ProviderKind::Saml
        ) {
            return Err(refused(
                "This provider cannot say when you signed in, so it cannot prove a recent \
                 sign-in. Nothing was granted.",
            ));
        }
        if !provider.config.fresh_sign_in {
            return Err(refused(
                "The operator has not set this provider to be asked to sign you in again \
                 (`fresh_sign_in = true`). Nothing was granted. Deny the request, and sign \
                 in from the CLI without `--admin` or `--fresh`.",
            ));
        }
        let now = self.now();
        if !crate::accounts::signed_in_just_now(identity.auth_time, now) {
            return Err(refused(&format!(
                "The provider did not sign you in again just now, so nothing was granted. \
                 Start again from {again_from} and sign in at the provider when asked."
            )));
        }
        // Within the last five minutes, and never later than now.
        let signed_in_at = identity
            .auth_time
            .map(|seconds| seconds.saturating_mul(SECOND).min(now));
        let Some(user) = signed_in.filter(|u| !u.disabled) else {
            return Err(refused("You are not signed in. Sign in and try again."));
        };
        let linked = self.linked_account(provider, identity).await?;
        if user.id.to_string() != reauth.user || linked.map(|u| u.id) != Some(user.id) {
            return Err(refused(
                "You signed in at the provider as someone else than the account that is \
                 approving. Nothing was granted.",
            ));
        }
        Ok((user, signed_in_at))
    }

    /// The end of a sign-in again at the provider: approves the device
    /// code if the provider says the person signed in within the last five
    /// minutes, as the account that asked. The token's sign-in is then the
    /// provider's. `signed_in` is that account:
    /// the user of the browser's session for `oidc`, whose callback is a
    /// navigation that carries the session cookie; for `saml`, whose post
    /// from the provider's site does not carry it (`SameSite=Lax`), the
    /// user the waiting sign-in names, which only this browser's nonce
    /// cookie could select.
    pub(crate) async fn approve_after_reauthentication(
        &self,
        provider: &External,
        identity: &ExternalIdentity,
        reauth: &Reauthentication,
        signed_in: Option<User>,
        client_addr: IpAddr,
    ) -> Result<Approved> {
        let refused = |why: &str| Error::new(ErrorCode::AuthForbidden, why.to_owned());
        let (user, signed_in_at) = self
            .checked_reauthentication(provider, identity, reauth, signed_in, "the code page")
            .await?;
        let gone = || {
            refused("This sign-in was decided already or has expired. Run `openseat login` again.")
        };
        let Ok(id) = reauth.device.parse::<DeviceCodeId>() else {
            return Err(gone());
        };
        let row = self.inner.store.device_code(id).await.map_err(db)?;
        let Some(row) = row else {
            return Err(gone());
        };
        if parse_scopes(&row.scopes).contains(&TokenScope::Admin)
            && !self.user_may_ask_admin(&user).await?
        {
            return Err(refused("Your account does not hold a server permission."));
        }
        self.approve_device_code(&row, user.id, &user.name, signed_in_at, client_addr)
            .await?
            .ok_or_else(gone)
    }

    /// `POST /auth/device/token`: one poll with a device code. `Ok(Err)`
    /// is an answer of the grant, not a failure of the Hub.
    pub async fn device_poll(
        &self,
        device_code: &str,
        client_addr: IpAddr,
    ) -> Result<std::result::Result<DeviceTokenResponse, DevicePollError>> {
        // Anything else cannot be a device code; do not hash a megabyte.
        if device_code.len() != 43 {
            return Ok(Err(DevicePollError::ExpiredToken));
        }
        let store = &self.inner.store;
        let now = self.now();
        let hash = openseat_secrets::token_hash(device_code);
        let row = match store
            .poll_device_code(&hash, now, POLL_INTERVAL)
            .await
            .map_err(db)?
        {
            DevicePoll::Unknown | DevicePoll::Expired => {
                return Ok(Err(DevicePollError::ExpiredToken));
            }
            DevicePoll::TooSoon => return Ok(Err(DevicePollError::SlowDown)),
            DevicePoll::Pending => return Ok(Err(DevicePollError::AuthorizationPending)),
            DevicePoll::Denied => return Ok(Err(DevicePollError::AccessDenied)),
            DevicePoll::Granted(row) => row,
        };
        let user = match row.user_id {
            Some(id) => store.user(id).await.map_err(db)?,
            None => None,
        };
        // The account may have been disabled since it approved.
        let Some(user) = user.filter(|u| !u.disabled) else {
            return Ok(Err(DevicePollError::AccessDenied));
        };
        let mut scopes = parse_scopes(&row.scopes);
        if !self.user_may_ask_admin(&user).await? {
            scopes.retain(|s| *s != TokenScope::Admin);
        }
        if scopes.is_empty() {
            return Ok(Err(DevicePollError::AccessDenied));
        }
        let expires_at = now + DEFAULT_TOKEN_LIFE.min(self.max_token_life());
        // The token's sign-in is the one the approval proved, if any.
        // Without one, as for an approval by a session whose own sign-in is
        // not recent, the token is still the person's and never counts as
        // a recent sign-in.
        let issued = self
            .insert_token(
                &user,
                &row.label,
                scopes.clone(),
                expires_at,
                row.signed_in_at,
            )
            .await?;
        let event = Event::new("token.created", now)
            .actor(user.id, Some(client_addr))
            .detail(token_detail(&issued.token, &user.name));
        self.record(event);
        Ok(Ok(DeviceTokenResponse {
            id: issued.token.id,
            token: issued.value,
            expires_at: Timestamp::from_millis(expires_at),
            scopes,
            user: user.name,
        }))
    }
}
