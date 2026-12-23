//! API tokens: creation, listing, revocation, and the password exchange
//! that `openseat login` uses. Look-up by value is in [`crate::cache`].

use crate::local::is_change_token;
use crate::{Auth, DAY, Principal, db, internal, random_value};
use openseat_store::model::{Millis, Token, User};
use openseat_store::repo::Store;
use openseat_types::api::Timestamp;
use openseat_types::api::auth::{TOKEN_PREFIX, TokenRequest, TokenResponse};
use openseat_types::api::tokens::{Needed, TokenForm, TokenScope};
use openseat_types::event::Event;
use openseat_types::id::{TokenId, UserId};
use openseat_types::{Error, ErrorCode, Result};
use std::net::IpAddr;

/// How long a token lives when no expiry is given, and a CLI token always.
pub const DEFAULT_TOKEN_LIFE: Millis = 30 * DAY;
/// How long a token of Posit Connect's form lives when no expiry is given.
pub const DEFAULT_CONNECT_TOKEN_LIFE: Millis = 90 * DAY;
/// How far beyond `auth.token_max_lifetime` an asked expiry may lie and
/// still be clamped to the maximum rather than refused: the client that
/// turns `--expires 365d` into a time reads its own clock.
pub const EXPIRY_SLACK: Millis = 5 * 60_000;
pub(crate) const MAX_LABEL_BYTES: usize = 200;
/// The most characters of a label that the requester of a sign-in gives.
pub(crate) const MAX_GIVEN_LABEL_CHARS: usize = MAX_LABEL_BYTES / 4;

/// Whether a character shows nothing and changes how its neighbours are
/// shown: the marks that reverse the direction of text, join or split
/// letters invisibly, or tag text. In a label that a person reads before
/// approving something, they can make one text look like another.
pub(crate) fn is_invisible(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{00AD}'                   // soft hyphen
            | '\u{034F}'                 // combining grapheme joiner
            | '\u{061C}'                 // Arabic letter mark
            | '\u{115F}' | '\u{1160}'    // Hangul fillers
            | '\u{17B4}' | '\u{17B5}'
            | '\u{180B}'..='\u{180F}'    // Mongolian selectors and separator
            | '\u{200B}'..='\u{200F}'    // zero width, direction marks
            | '\u{2028}'..='\u{202E}'    // separators, embeddings, overrides
            | '\u{2060}'..='\u{206F}'    // word joiner, isolates, deprecated formats
            | '\u{3164}' | '\u{FFA0}'    // more fillers
            | '\u{FE00}'..='\u{FE0F}'    // variation selectors
            | '\u{FEFF}'                 // byte order mark
            | '\u{FFF0}'..='\u{FFFB}'    // specials and interlinear annotation
            | '\u{1BCA0}'..='\u{1BCA3}'  // shorthand format controls
            | '\u{1D173}'..='\u{1D17A}'  // musical format controls
            | '\u{E0000}'..='\u{E0FFF}'  // tags and variation selectors
        )
}

/// A label as a requester gave it, made fit to show: without characters
/// that are invisible, with every white space a single space, and cut to
/// 50 characters. `default` when nothing is left.
pub(crate) fn clean_label(given: &str, default: &str) -> String {
    let visible: String = given
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !is_invisible(*c))
        .collect();
    let label: String = visible
        .split(' ')
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_GIVEN_LABEL_CHARS)
        .collect();
    let label = label.trim_end();
    if label.is_empty() {
        default.to_owned()
    } else {
        label.to_owned()
    }
}

/// What to create.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewToken {
    pub label: String,
    /// At least one.
    pub scopes: Vec<TokenScope>,
    /// When absent, 30 days from now.
    pub expires_at: Option<Millis>,
    /// Another user to create it for. Administrators only.
    pub user: Option<UserId>,
}

/// A token that was just created.
#[derive(Clone, PartialEq, Eq)]
pub struct IssuedToken {
    pub token: Token,
    /// The scopes, as stored in `token`.
    pub scopes: Vec<TokenScope>,
    /// The value. It is shown once and not stored.
    pub value: String,
}

// The value is a credential and must not reach a log.
impl std::fmt::Debug for IssuedToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedToken")
            .field("id", &self.token.id)
            .finish_non_exhaustive()
    }
}

fn forbidden(message: &str) -> Error {
    Error::new(ErrorCode::AuthForbidden, message)
}

fn is_admin(principal: &Principal) -> bool {
    crate::admin::require(
        principal,
        openseat_types::permissions::Perm::ServerTokensManage,
    )
    .is_ok()
}

/// What an event says about a token: never its value or hash.
pub(crate) fn token_detail(token: &Token, owner: &str) -> serde_json::Value {
    serde_json::json!({
        "token": token.id.to_string(),
        "label": token.label,
        "user": owner,
        "scopes": token.scopes,
        "form": token.form.as_str(),
    })
}

fn invalid(message: &str) -> Error {
    Error::new(ErrorCode::RequestInvalid, message)
}

impl<S: Store + Clone + 'static> Auth<S> {
    pub(crate) async fn insert_token(
        &self,
        user: &User,
        label: &str,
        scopes: Vec<TokenScope>,
        expires_at: Millis,
        signed_in_at: Option<Millis>,
    ) -> Result<IssuedToken> {
        self.insert_token_of(
            TokenForm::Hub,
            user,
            label,
            scopes,
            expires_at,
            signed_in_at,
        )
        .await
    }

    /// Stores a new token of `form`. The expiry is never later than
    /// `auth.token_max_lifetime` from now; a caller that let the person
    /// choose it has refused a later one already.
    pub(crate) async fn insert_token_of(
        &self,
        form: TokenForm,
        user: &User,
        label: &str,
        scopes: Vec<TokenScope>,
        expires_at: Millis,
        signed_in_at: Option<Millis>,
    ) -> Result<IssuedToken> {
        let now = self.now();
        let expires_at = expires_at.min(now.saturating_add(self.max_token_life()));
        let value = match form {
            TokenForm::Hub => format!("{TOKEN_PREFIX}{}", random_value()?),
            TokenForm::Connect => openseat_secrets::random_connect_token().map_err(internal)?,
            // Only the dashboard's exchange makes one (`crate::dashboard`).
            TokenForm::Dashboard => {
                return Err(invalid(
                    "A token of the `dashboard` form is made only by the dashboard's exchange.",
                ));
            }
        };
        let token = Token {
            id: TokenId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            user_id: user.id,
            hash: openseat_secrets::token_hash(&value),
            scopes: scopes.iter().map(ToString::to_string).collect(),
            expires_at,
            last_used_at: None,
            label: label.to_owned(),
            interactive: signed_in_at.is_some(),
            signed_in_at,
            form,
        };
        self.inner.store.insert_token(&token).await.map_err(db)?;
        // An interactive token comes from a sign-in in person.
        if let Some(at) = signed_in_at {
            self.inner
                .store
                .record_sign_in(user.id, at)
                .await
                .map_err(db)?;
        }
        Ok(IssuedToken {
            token,
            scopes,
            value,
        })
    }

    /// Creates a token for the actor, or as an administrator for another
    /// user. A token cannot create one with a scope it lacks, and `admin`
    /// is only for accounts with the `admin` role.
    ///
    /// A caller that is a sign-in session (a cookie) needs a proof from
    /// the last five minutes (DB-17), for every scope; see
    /// [`Principal::require_fresh_session_proof`]. A page makes its token
    /// with [`Auth::create_token_proved`] instead, after it checked the
    /// proof itself. A caller that is a token is not asked for it.
    pub async fn create_token(&self, actor: &Principal, new: NewToken) -> Result<IssuedToken> {
        if actor.session.is_some() {
            actor.require_fresh_session_proof(self.now())?;
        }
        self.make_token(actor, new).await
    }

    pub(crate) async fn make_token(&self, actor: &Principal, new: NewToken) -> Result<IssuedToken> {
        // Whatever the route, the dashboard's token makes no other token.
        if actor.is_dashboard() {
            return Err(crate::dashboard::review_required());
        }
        let now = self.now();
        let label = new.label.trim();
        if label.is_empty() || label.len() > MAX_LABEL_BYTES || label.chars().any(is_invisible) {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                "Give the token a label of 1 to 200 bytes (as many letters of plain ASCII, fewer \
                 of others) that says what it is for.",
            ));
        }
        if new.scopes.is_empty() {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                "Give the token at least one scope: `read`, `deploy`, `deploy:<space>`, `run`, `run:<space>` or `admin`.",
            ));
        }
        // A default beyond `auth.token_max_lifetime` is cut to it; a time
        // the person gave is refused, unless it is within the slack.
        let expires_at = new
            .expires_at
            .unwrap_or(now + DEFAULT_TOKEN_LIFE.min(self.max_token_life()));
        let expires_at = self.check_expiry(expires_at)?;
        let owner = match new.user {
            Some(other) if other != actor.user.id => {
                crate::admin::require(
                    actor,
                    openseat_types::permissions::Perm::ServerTokensManage,
                )?;
                let user = self.inner.store.user(other).await.map_err(db)?;
                let user = user.filter(|u| !u.disabled).ok_or_else(|| {
                    Error::new(
                        ErrorCode::RequestInvalid,
                        "The user does not exist or is disabled.",
                    )
                })?;
                // Whoever holds the token acts as the account: it holds
                // nothing the actor does not (AC-18, AC-45).
                self.require_target_within(
                    actor,
                    user.id,
                    &user.name,
                    crate::permissions::Act::Identity,
                    "token.create",
                )
                .await?;
                user
            }
            _ => actor.user.clone(),
        };
        for scope in &new.scopes {
            let (needed, space) = match scope {
                TokenScope::Read => (Needed::Read, None),
                TokenScope::Deploy { space } => (Needed::Deploy, space.as_ref()),
                TokenScope::Run { space } => (Needed::Run, space.as_ref()),
                TokenScope::Admin => (Needed::Admin, None),
            };
            if !actor.allows(needed, space) {
                return Err(forbidden(&format!(
                    "The token you are using lacks the scope `{scope}`, so it cannot create a \
                     token that has it."
                )));
            }
            if *scope == TokenScope::Admin && !self.user_holds_admin(&owner).await? {
                return Err(forbidden(
                    "The scope `admin` is only for users with the `admin` role.",
                ));
            }
        }
        let mut scopes = new.scopes;
        scopes.sort();
        scopes.dedup();
        // A token made with `tokens create` is never interactive (B14).
        let issued = self
            .insert_token(&owner, label, scopes, expires_at, None)
            .await?;
        self.record(
            self.event_by("token.created", actor)
                .detail(token_detail(&issued.token, &owner.name)),
        );
        Ok(issued)
    }

    /// The expiry a new token gets: an expiry in the past is refused; one
    /// beyond `auth.token_max_lifetime` by at most [`EXPIRY_SLACK`] is
    /// clamped to the maximum, since a client computes `--expires 365d` on
    /// its own clock; one further ahead is refused.
    fn check_expiry(&self, expires_at: Millis) -> Result<Millis> {
        let now = self.now();
        if expires_at <= now {
            return Err(invalid(
                "The expiry is in the past. Give a time in the future.",
            ));
        }
        let max = self.max_token_life();
        let latest = now.saturating_add(max);
        if expires_at <= latest {
            return Ok(expires_at);
        }
        if expires_at - latest <= EXPIRY_SLACK {
            return Ok(latest);
        }
        Err(invalid(&format!(
            "The expiry is too far ahead: this Hub's tokens live at most {} days \
             (`auth.token_max_lifetime`). Give an earlier one.",
            max / DAY
        )))
    }

    /// Creates a token of Posit Connect's form for the actor (§7). Its
    /// scopes are `deploy` (also when none are given), or `read` and
    /// `deploy:<space>` together; never `run` or `admin`. It may be created
    /// only while the extension is on, only for oneself, and only by a
    /// person who signed in within 15 minutes: `caller_signed_in` is the
    /// check of the caller (a token from `openseat login`), run here after
    /// the cheaper refusals. The account page does not come here: it uses
    /// `create_connect_token_proved`, with a fresh proof.
    pub async fn create_connect_token(
        &self,
        actor: &Principal,
        new: NewToken,
        recent_sign_in: impl FnOnce(&Principal, Millis) -> Result<()>,
    ) -> Result<IssuedToken> {
        let now = self.now();
        if !self.inner.config.connect_tokens {
            return Err(Error::new(
                ErrorCode::ConnectDisabled,
                "This Hub does not take Posit Connect's clients, so it makes no tokens for them. \
                 The operator can switch the extension on with `[extensions.connect] enabled = \
                 true`.",
            ));
        }
        let label = new.label.trim();
        if label.is_empty() || label.len() > MAX_LABEL_BYTES || label.chars().any(is_invisible) {
            return Err(invalid(
                "Give the token a label of 1 to 200 bytes (as many letters of plain ASCII, fewer \
                 of others) that says what it is for.",
            ));
        }
        if new.user.is_some_and(|other| other != actor.user.id) {
            return Err(invalid(
                "A token for Posit Connect's clients is made only by its own user, signed in.",
            ));
        }
        let mut scopes = new.scopes;
        scopes.sort();
        scopes.dedup();
        if scopes.is_empty() {
            scopes = vec![TokenScope::DEPLOY];
        }
        let shape_ok = matches!(
            scopes.as_slice(),
            [TokenScope::Deploy { space: None }]
                | [TokenScope::Read, TokenScope::Deploy { space: Some(_) }]
        );
        if !shape_ok {
            return Err(invalid(
                "A token for Posit Connect's clients has the scope `deploy`, or `read` and \
                 `deploy:<space>` together. It never has `run` or `admin`, and `deploy:<space>` \
                 needs `read` beside it, for registering and looking content up.",
            ));
        }
        let expires_at = new
            .expires_at
            .unwrap_or(now + DEFAULT_CONNECT_TOKEN_LIFE.min(self.max_token_life()));
        let expires_at = self.check_expiry(expires_at)?;
        recent_sign_in(actor, now)?;
        for scope in &scopes {
            let (needed, space) = match scope {
                TokenScope::Read => (Needed::Read, None),
                TokenScope::Deploy { space } => (Needed::Deploy, space.as_ref()),
                TokenScope::Run { space } => (Needed::Run, space.as_ref()),
                TokenScope::Admin => (Needed::Admin, None),
            };
            if !actor.allows(needed, space) {
                return Err(forbidden(&format!(
                    "The token you are using lacks the scope `{scope}`, so it cannot create a \
                     token that has it."
                )));
            }
        }
        let issued = self
            .insert_token_of(
                TokenForm::Connect,
                &actor.user,
                label,
                scopes,
                expires_at,
                None,
            )
            .await?;
        self.record(
            self.event_by("token.created", actor)
                .detail(token_detail(&issued.token, &actor.user.name)),
        );
        Ok(issued)
    }

    /// The tokens of the actor, or as an administrator those of another
    /// user (`Some`) — oldest first. Values are never listed.
    pub async fn list_tokens(&self, actor: &Principal, user: Option<UserId>) -> Result<Vec<Token>> {
        let user = user.unwrap_or(actor.user.id);
        if user != actor.user.id && !is_admin(actor) {
            return Err(forbidden(
                "Only an administrator may list another user's tokens.",
            ));
        }
        let tokens = self.inner.store.list_tokens(Some(user)).await.map_err(db)?;
        Ok(tokens
            .into_iter()
            .filter(|t| !is_change_token(t) && t.form != TokenForm::Dashboard)
            .collect())
    }

    /// Revokes a token: the actor's own, or any as an administrator. The
    /// token stops working on this node at once. Revoking a token that does
    /// not exist succeeds.
    pub async fn revoke_token(&self, actor: &Principal, id: TokenId) -> Result<()> {
        let store = &self.inner.store;
        let Some(token) = store.token(id).await.map_err(db)? else {
            return Ok(());
        };
        if token.user_id != actor.user.id && !is_admin(actor) {
            return Err(forbidden(
                "Only an administrator may revoke another user's token.",
            ));
        }
        store.delete_token(id).await.map_err(db)?;
        self.inner.cache.invalidate_token(id);
        let owner = store.user(token.user_id).await.map_err(db)?;
        let owner = owner.map_or_else(String::new, |u| u.name);
        self.record(
            self.event_by("token.revoked", actor)
                .detail(token_detail(&token, &owner)),
        );
        Ok(())
    }

    /// `POST /auth/token`: exchanges a user name and password for a token
    /// that lives 30 days and has the scopes `read`, `deploy` and `run`, and
    /// `admin` when it is asked for by an administrator. The same
    /// throttling applies as to a sign-in. An account with a one-time
    /// password gets `auth.password_change_required` and no token.
    pub async fn exchange_password(
        &self,
        request: &TokenRequest,
        client_addr: IpAddr,
    ) -> Result<TokenResponse> {
        let user = self
            .verified_user(&request.username, &request.password, client_addr)
            .await?;
        let mut scopes = vec![TokenScope::Read, TokenScope::DEPLOY, TokenScope::RUN];
        if request.admin {
            if !self.user_holds_admin(&user).await? {
                return Err(forbidden(
                    "Only a user with the `admin` role may ask for the `admin` scope. Sign in \
                     without `--admin`.",
                ));
            }
            scopes.push(TokenScope::Admin);
        }
        let label = clean_label(&request.label, "openseat login");
        let now = self.now();
        let expires_at = now + DEFAULT_TOKEN_LIFE.min(self.max_token_life());
        // The person typed their password just now: the token is
        // interactive, and this is its sign-in.
        let issued = self
            .insert_token(&user, &label, scopes, expires_at, Some(now))
            .await?;
        let event = Event::new("token.created", self.now())
            .actor(user.id, Some(client_addr))
            .detail(token_detail(&issued.token, &user.name));
        self.record(event);
        Ok(TokenResponse {
            id: Some(issued.token.id),
            token: issued.value,
            expires_at: Timestamp::from_millis(expires_at),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_given_label_is_made_fit_to_show() {
        assert_eq!(clean_label("  ada's laptop ", "d"), "ada's laptop");
        assert_eq!(clean_label("", "openseat login"), "openseat login");
        assert_eq!(clean_label(" \t\n", "openseat login"), "openseat login");
        // Text that would be shown in another order than it is stored.
        assert_eq!(clean_label("build\u{202E}revres", "d"), "buildrevres");
        assert_eq!(clean_label("\u{2066}ci\u{2069}\u{200F}", "d"), "ci");
        // Letters that are not there.
        assert_eq!(clean_label("ad\u{200B}min\u{FEFF}\u{00AD}", "d"), "admin");
        assert_eq!(clean_label("\u{200B}\u{2060}", "d"), "d");
        assert_eq!(clean_label("tag\u{E0041}\u{E007F}", "d"), "tag");
        // Lines and runs of space are one space.
        assert_eq!(
            clean_label("one\r\ntwo\u{2028}three   four", "d"),
            "one two three four"
        );
        assert_eq!(
            clean_label("wide\u{3000}space\u{00A0}here", "d"),
            "wide space here"
        );
        // Other scripts are text.
        assert_eq!(clean_label("笔记本 λ ноутбук", "d"), "笔记本 λ ноутбук");
        // Cut by characters, not in the middle of one.
        let long = clean_label(&"é".repeat(300), "d");
        assert_eq!(long.chars().count(), MAX_GIVEN_LABEL_CHARS);
        assert_eq!(
            clean_label(&format!("{} x", "a".repeat(49)), "d"),
            "a".repeat(49)
        );
    }
}
