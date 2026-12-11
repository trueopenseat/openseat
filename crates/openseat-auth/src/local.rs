//! The local password provider: hashing, the password policy, throttling
//! of failed sign-ins, and one-time passwords.

use crate::{Auth, DAY, MINUTE, SECOND, db, internal, random_value};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use openseat_store::model::{AttemptPolicy, LoginReservation, Millis, ServerRole, Token, User};
use openseat_store::repo::Store;
use openseat_types::api::auth::{CHANGE_TOKEN_PREFIX, MIN_PASSWORD_LEN, PasswordChangeRequired};
use openseat_types::config::LocalSignIn;
use openseat_types::event::Event;
use openseat_types::id::{SessionId, TokenId, UserId};
use openseat_types::{Error, ErrorCode, Result};
use std::net::IpAddr;
use std::sync::Arc;

/// Failures that cost nothing. Each failure after them is delayed.
pub const FREE_FAILURES: i64 = 5;
/// The first delay, which doubles with each further failure.
pub const FIRST_DELAY: Millis = SECOND;
/// The longest delay.
pub const MAX_DELAY: Millis = 5 * MINUTE;
/// How long a one-time password can be used.
pub const ONE_TIME_PASSWORD_LIFE: Millis = DAY;
/// How long the token of a forced password change can be used.
pub const CHANGE_TOKEN_LIFE: Millis = 10 * MINUTE;
/// How long a count of failures is kept after its delay has passed.
pub(crate) const ATTEMPT_MEMORY: Millis = 60 * MINUTE;
/// The scope that marks a stored token as a change token. It is not a
/// scope of the API, so such a token never authenticates a request.
pub(crate) const CHANGE_SCOPE: &str = "password_change";
/// Longer passwords are refused, so that hashing has a bounded cost.
pub const MAX_PASSWORD_BYTES: usize = 1024;
const MAX_NAME_BYTES: usize = 256;

/// The cost of an Argon2id hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HashParams {
    pub memory_kib: u32,
    pub iterations: u32,
    pub lanes: u32,
}

impl Default for HashParams {
    /// 19 MiB, 2 iterations, 1 lane: the OWASP minimum.
    fn default() -> Self {
        Self {
            memory_kib: 19 * 1024,
            iterations: 2,
            lanes: 1,
        }
    }
}

/// Hashes and verifies passwords with Argon2id.
#[derive(Clone, Copy, Debug)]
pub struct Hasher {
    params: HashParams,
}

impl Hasher {
    pub fn new(params: HashParams) -> Self {
        Self { params }
    }

    fn argon2(&self) -> Result<Argon2<'static>> {
        let p = self.params;
        let params = Params::new(p.memory_kib, p.iterations, p.lanes, None).map_err(internal)?;
        Ok(Argon2::new(Algorithm::Argon2id, Version::V0x13, params))
    }

    /// The hash to store, with its salt and parameters, in PHC text.
    pub fn hash(&self, password: &str) -> Result<String> {
        let mut salt = [0u8; 16];
        getrandom::fill(&mut salt).map_err(internal)?;
        let salt = SaltString::encode_b64(&salt).map_err(internal)?;
        let hash = self
            .argon2()?
            .hash_password(password.as_bytes(), &salt)
            .map_err(internal)?;
        Ok(hash.to_string())
    }

    /// Whether `password` is the one that was hashed. The cost is the one
    /// stored with the hash. A text that is not a hash matches nothing.
    pub fn verify(&self, password: &str, stored: &str) -> bool {
        let Ok(parsed) = PasswordHash::new(stored) else {
            return false;
        };
        Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok()
    }
}

/// The password policy: at least 12 characters.
pub fn check_password_policy(password: &str) -> Result<()> {
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Err(Error::new(
            ErrorCode::RequestInvalid,
            format!("The password is too short. Use at least {MIN_PASSWORD_LEN} characters."),
        ));
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(Error::new(
            ErrorCode::RequestInvalid,
            format!("The password is too long. Use at most {MAX_PASSWORD_BYTES} bytes."),
        ));
    }
    Ok(())
}

/// The throttling of failed sign-ins, as the store applies it.
pub(crate) const POLICY: AttemptPolicy = AttemptPolicy {
    free_failures: FREE_FAILURES,
    first_delay: FIRST_DELAY,
    max_delay: MAX_DELAY,
};

/// How long the next attempt must wait after `failures` failures in a row.
pub fn delay_after(failures: i64) -> Millis {
    POLICY.delay_after(failures)
}

fn invalid_credentials() -> Error {
    Error::new(
        ErrorCode::AuthInvalidCredentials,
        "The user name or password is wrong.",
    )
}

pub(crate) fn throttled(wait: Millis) -> Error {
    let seconds = (wait.max(0) + SECOND - 1) / SECOND;
    Error::new(
        ErrorCode::AuthThrottled,
        format!(
            "Too many failed sign-ins for this account from your address. Wait {seconds} \
             seconds and try again."
        ),
    )
    .with_detail(serde_json::json!({ "retry_after_seconds": seconds }))
}

/// A one-time password, shown once to whoever asked for it.
#[derive(Clone, PartialEq, Eq)]
pub struct OneTimePassword {
    pub user: User,
    pub password: String,
    pub expires_at: Millis,
}

// The password must not reach a log.
impl std::fmt::Debug for OneTimePassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OneTimePassword")
            .field("user", &self.user.name)
            .finish_non_exhaustive()
    }
}

pub(crate) fn is_change_token(token: &Token) -> bool {
    token.scopes.iter().any(|s| s == CHANGE_SCOPE)
}

impl<S: Store + Clone + 'static> Auth<S> {
    /// Waits for a turn to hash. Each hash takes tens of megabytes and a
    /// processor for tens of milliseconds, so only a few run at once; a
    /// request that waits too long is turned away and can try again.
    async fn hash_turn(&self) -> Result<tokio::sync::OwnedSemaphorePermit> {
        let slots = Arc::clone(&self.inner.hash_slots);
        match tokio::time::timeout(self.inner.config.hash_wait, slots.acquire_owned()).await {
            Ok(Ok(permit)) => Ok(permit),
            Ok(Err(closed)) => Err(internal(closed)),
            Err(_) => Err(Error::new(
                ErrorCode::AuthThrottled,
                "The Hub is checking too many passwords at the moment. Wait a few seconds and \
                 try again.",
            )
            .with_detail(serde_json::json!({ "retry_after_seconds": 5 }))),
        }
    }

    pub(crate) async fn hash_password(&self, password: &str) -> Result<String> {
        let hasher = self.inner.hasher;
        let password = password.to_owned();
        let turn = self.hash_turn().await?;
        // Hashing takes tens of milliseconds: keep it off the request
        // threads. The turn goes into the thread, so that it is held until
        // the hash is done even if the request is given up.
        tokio::task::spawn_blocking(move || {
            let _turn = turn;
            hasher.hash(&password)
        })
        .await
        .map_err(internal)?
    }

    async fn verify_password(&self, password: &str, stored: &str) -> Result<bool> {
        let hasher = self.inner.hasher;
        let (password, stored) = (password.to_owned(), stored.to_owned());
        let turn = self.hash_turn().await?;
        tokio::task::spawn_blocking(move || {
            let _turn = turn;
            hasher.verify(&password, &stored)
        })
        .await
        .map_err(internal)
    }

    /// Checks a user name and password, with throttling. Returns the
    /// account, which may still have to change its password.
    ///
    /// The attempt is counted before the password is looked at, in one
    /// step in the database, so that attempts made at the same moment
    /// cannot all be checked: no more pass than one after another would. A
    /// success clears the count.
    ///
    /// Fails with `auth.throttled` while a delay runs and for every failure
    /// after the fifth in a row, and with `auth.invalid_credentials` for
    /// the other failures. Nothing in the answer or its timing says whether
    /// the account exists.
    pub(crate) async fn check_password(
        &self,
        username: &str,
        password: &str,
        client_addr: IpAddr,
    ) -> Result<User> {
        // A name with U+0000 is stored by neither database, as the name of
        // the attempt (C39): refused as every other wrong name is.
        if username.is_empty() || username.len() > MAX_NAME_BYTES || username.contains('\0') {
            return Err(invalid_credentials());
        }
        let store = &self.inner.store;
        let now = self.now();
        let user = store.user_by_name(username).await.map_err(db)?;
        // An IPv6 address is counted with its /64 network.
        let counted = crate::limit::counted_addr(client_addr);
        let reserved = store
            .reserve_login_attempt(username, counted, now, POLICY)
            .await
            .map_err(db)?;
        let failures = match reserved {
            LoginReservation::Allowed(attempt) => attempt.failures,
            LoginReservation::Refused(attempt) => {
                self.sign_in_event("sign_in.throttled", user.as_ref(), client_addr);
                return Err(throttled(attempt.next_allowed_at - now));
            }
        };

        // An unknown account costs one hash too, and so does an account
        // without a local password.
        let stored = user
            .as_ref()
            .and_then(|u| u.password_hash.as_deref())
            .unwrap_or(self.inner.dummy_hash.as_str());
        let matches =
            password.len() <= MAX_PASSWORD_BYTES && self.verify_password(password, stored).await?;
        // `auth.local = "admin_only"`: the password of any other account is
        // refused whether it is right or not, so that the answer says
        // nothing about it.
        let local_allowed =
            |u: &User| self.inner.config.local == LocalSignIn::All || u.role == ServerRole::Admin;
        let mut refusal = None;
        if let Some(u) = &user
            && matches
            && u.password_hash.is_some()
            && !u.disabled
            && local_allowed(u)
        {
            match u.otp_expires_at {
                Some(expires) if u.must_change_password && expires <= now => {
                    refusal = Some(Error::new(
                        ErrorCode::AuthInvalidCredentials,
                        "The one-time password has expired. Ask an administrator for a new one.",
                    ));
                }
                _ => {
                    store
                        .delete_login_attempt(username, counted)
                        .await
                        .map_err(db)?;
                    return Ok(u.clone());
                }
            }
        }

        if failures > FREE_FAILURES {
            self.sign_in_event("sign_in.throttled", user.as_ref(), client_addr);
            return Err(throttled(delay_after(failures)));
        }
        self.sign_in_event("sign_in.failed", user.as_ref(), client_addr);
        Err(refusal.unwrap_or_else(invalid_credentials))
    }

    /// The user name is recorded only when it is an account's: what was
    /// typed into the name field may be a password.
    fn sign_in_event(&self, kind: &str, user: Option<&User>, addr: IpAddr) {
        let mut event = Event::new(kind, self.now());
        event.source_addr = Some(addr);
        if let Some(u) = user {
            event.actor_id = Some(u.id);
            event.detail = serde_json::json!({ "user": u.name });
        }
        self.record(event);
    }

    /// As [`Auth::check_password`], and an account that must change its
    /// password gets `auth.password_change_required` with a change token:
    /// it can do nothing else.
    pub(crate) async fn verified_user(
        &self,
        username: &str,
        password: &str,
        client_addr: IpAddr,
    ) -> Result<User> {
        let user = self.check_password(username, password, client_addr).await?;
        if !user.must_change_password {
            return Ok(user);
        }
        let change_token = self.issue_change_token(&user).await?;
        Err(Error::new(
            ErrorCode::AuthPasswordChangeRequired,
            "This is a one-time password. Choose a new password to continue.",
        )
        .with_detail(PasswordChangeRequired { change_token }))
    }

    async fn issue_change_token(&self, user: &User) -> Result<String> {
        let store = &self.inner.store;
        let now = self.now();
        // Only the newest change token of an account works.
        for old in store.list_tokens(Some(user.id)).await.map_err(db)? {
            if is_change_token(&old) {
                store.delete_token(old.id).await.map_err(db)?;
            }
        }
        let value = format!("{CHANGE_TOKEN_PREFIX}{}", random_value()?);
        let token = Token {
            id: TokenId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            user_id: user.id,
            hash: openseat_secrets::token_hash(&value),
            scopes: vec![CHANGE_SCOPE.to_owned()],
            expires_at: now + CHANGE_TOKEN_LIFE,
            last_used_at: None,
            label: "password change".to_owned(),
            interactive: false,
            signed_in_at: None,
            form: openseat_types::api::tokens::TokenForm::Hub,
        };
        store.insert_token(&token).await.map_err(db)?;
        Ok(value)
    }

    /// Changes the password of an account that signed in with a one-time
    /// password, given the change token it received. The token works once.
    /// All sessions of the account end and all its API tokens are revoked.
    pub async fn change_password_with_token(
        &self,
        change_token: &str,
        new_password: &str,
        client_addr: Option<IpAddr>,
    ) -> Result<User> {
        let refused = || {
            Error::new(
                ErrorCode::AuthInvalidCredentials,
                "The password-change token is not valid or has expired. Sign in again with the \
                 one-time password.",
            )
        };
        if !change_token.starts_with(CHANGE_TOKEN_PREFIX) {
            return Err(refused());
        }
        let store = &self.inner.store;
        let now = self.now();
        let hash = openseat_secrets::token_hash(change_token);
        let token = store.token_by_hash(&hash).await.map_err(db)?;
        let Some(token) = token.filter(|t| is_change_token(t) && t.expires_at > now) else {
            return Err(refused());
        };
        let user = store.user(token.user_id).await.map_err(db)?;
        let Some(user) = user.filter(|u| !u.disabled) else {
            return Err(refused());
        };
        let user = self.store_new_password(user, new_password).await?;
        self.revoke_credentials(user.id, None).await?;
        let mut event = Event::new("password.changed", now).actor(user.id, client_addr);
        event.detail = serde_json::json!({ "user": user.name, "one_time": true });
        self.record(event);
        Ok(user)
    }

    /// Changes the password of a signed-in user, who proves the current
    /// one. The user's other sessions end; `keep` is the session the
    /// request came with, if any. All the user's API tokens are revoked,
    /// the one the request came with too: whoever holds one signs in again
    /// with the new password. Wrong current passwords are throttled as
    /// failed sign-ins are.
    pub async fn change_password(
        &self,
        user_id: UserId,
        current_password: &str,
        new_password: &str,
        keep: Option<SessionId>,
        client_addr: IpAddr,
    ) -> Result<User> {
        let store = &self.inner.store;
        let Some(user) = store.user(user_id).await.map_err(db)? else {
            return Err(invalid_credentials());
        };
        let user = self
            .check_password(&user.name, current_password, client_addr)
            .await?;
        let user = self.store_new_password(user, new_password).await?;
        self.revoke_credentials(user.id, keep).await?;
        let mut event =
            Event::new("password.changed", self.now()).actor(user.id, Some(client_addr));
        event.detail = serde_json::json!({ "user": user.name });
        self.record(event);
        Ok(user)
    }

    async fn store_new_password(&self, mut user: User, new_password: &str) -> Result<User> {
        check_password_policy(new_password)?;
        if let Some(current) = &user.password_hash
            && self.verify_password(new_password, current).await?
        {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                "The new password is the same as the current one. Choose a different password.",
            ));
        }
        user.password_hash = Some(self.hash_password(new_password).await?);
        user.must_change_password = false;
        user.otp_expires_at = None;
        user.updated_at = self.now();
        self.inner.store.update_user(&user).await.map_err(db)
    }

    /// Ends the sessions and content sessions of a user, except `keep`,
    /// here and in the cache.
    pub(crate) async fn end_sessions(&self, user: UserId, keep: Option<SessionId>) -> Result<()> {
        self.inner
            .store
            .delete_sessions_of_user(user, keep)
            .await
            .map_err(db)?;
        self.inner.cache.invalidate_user(user);
        Ok(())
    }

    /// Ends everything that was issued under the old password: the
    /// sessions and content sessions of a user, except `keep`, and all the
    /// user's API tokens, here and in the cache. A password is changed or
    /// reset because it may be known to someone else, and that someone may
    /// have made a token with it.
    pub(crate) async fn revoke_credentials(
        &self,
        user: UserId,
        keep: Option<SessionId>,
    ) -> Result<()> {
        self.inner
            .store
            .delete_credentials_of_user(user)
            .await
            .map_err(db)?;
        // An approval made with the old password is a credential not yet
        // collected.
        self.end_unclaimed_approvals(user).await?;
        self.end_sessions(user, keep).await
    }

    /// A new one-time password and its hash.
    pub(crate) async fn new_one_time_password(&self) -> Result<(String, String)> {
        // 20 characters of base64url: 120 random bits.
        let mut password = random_value()?;
        password.truncate(20);
        let hash = self.hash_password(&password).await?;
        Ok((password, hash))
    }

    /// Creates the first administrator, with a one-time password. Refuses
    /// when the Hub already has an administrator who can sign in.
    pub async fn init_admin(&self, name: &str, email: Option<&str>) -> Result<OneTimePassword> {
        let store = &self.inner.store;
        let users = store.list_users().await.map_err(db)?;
        if let Some(admin) = users
            .iter()
            .find(|u| u.role == ServerRole::Admin && !u.disabled)
        {
            return Err(Error::new(
                ErrorCode::AuthForbidden,
                format!(
                    "This Hub already has an administrator, `{}`. Sign in as an administrator \
                     to create further accounts or to reset a password.",
                    admin.name
                ),
            ));
        }
        let created = self.insert_user(name, email, ServerRole::Admin).await?;
        let mut event = Event::new("user.created", self.now());
        event.detail = serde_json::json!({
            "user": created.user.name, "role": "admin", "by": "init-admin"
        });
        self.record(event);
        Ok(created)
    }

    /// Stores a new account with a one-time password.
    pub(crate) async fn insert_user(
        &self,
        name: &str,
        email: Option<&str>,
        role: ServerRole,
    ) -> Result<OneTimePassword> {
        crate::admin::check_name("user", name)?;
        let now = self.now();
        let (password, password_hash) = self.new_one_time_password().await?;
        let user = User {
            id: UserId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            name: name.to_owned(),
            email: email.map(str::to_owned),
            role,
            password_hash: Some(password_hash),
            must_change_password: true,
            otp_expires_at: Some(now + ONE_TIME_PASSWORD_LIFE),
            disabled: false,
            mail_off: false,
            // Set by an administrator.
            email_verified: email.is_some(),
        };
        self.inner.store.insert_user(&user).await.map_err(db)?;
        Ok(OneTimePassword {
            expires_at: now + ONE_TIME_PASSWORD_LIFE,
            user,
            password,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_delay_doubles_from_one_second_to_five_minutes() {
        for free in 0..5 {
            assert_eq!(delay_after(free), 0);
        }
        assert_eq!(delay_after(5), 1_000);
        assert_eq!(delay_after(6), 2_000);
        assert_eq!(delay_after(7), 4_000);
        assert_eq!(delay_after(12), 128_000);
        assert_eq!(delay_after(13), 256_000);
        assert_eq!(delay_after(14), 300_000);
        assert_eq!(delay_after(500), 300_000);
        assert_eq!(delay_after(i64::MAX), 300_000);
    }

    #[test]
    fn the_policy_counts_characters_and_bounds_the_length() {
        assert!(check_password_policy("elevenchars").is_err());
        assert!(check_password_policy("twelve chars").is_ok());
        // Twelve characters, though more bytes.
        assert!(check_password_policy("ünïcödé-päss").is_ok());
        assert!(check_password_policy("").is_err());
        assert!(check_password_policy(&"a".repeat(MAX_PASSWORD_BYTES)).is_ok());
        let err = check_password_policy(&"a".repeat(MAX_PASSWORD_BYTES + 1)).unwrap_err();
        assert_eq!(err.code, ErrorCode::RequestInvalid);
    }

    #[test]
    fn a_hash_is_argon2id_with_the_stated_cost_and_verifies_only_its_password() {
        let hasher = Hasher::new(HashParams::default());
        let hash = hasher.hash("correct horse battery").unwrap();
        assert!(
            hash.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"),
            "{hash}"
        );
        assert!(hasher.verify("correct horse battery", &hash));
        assert!(!hasher.verify("correct horse batterz", &hash));
        assert!(!hasher.verify("", &hash));
        // The salt is random: the same password hashes differently.
        assert_ne!(hasher.hash("correct horse battery").unwrap(), hash);
    }

    #[test]
    fn a_text_that_is_not_a_hash_matches_no_password() {
        let hasher = Hasher::new(HashParams::default());
        for stored in ["", "plain", "$argon2id$", "$2b$12$abcdefghijklmnopqrstuv"] {
            assert!(!hasher.verify("anything at all", stored), "{stored}");
            assert!(!hasher.verify("", stored), "{stored}");
        }
    }
}
