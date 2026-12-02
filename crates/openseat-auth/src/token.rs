//! API tokens: creation, listing, revocation, and the password exchange
//! that `openseat login` uses. Look-up by value is in [`crate::cache`].

use crate::local::is_change_token;
use crate::{Auth, DAY, Principal, db, random_value};
use openseat_store::model::{Millis, ServerRole, Token, User};
use openseat_store::repo::Store;
use openseat_types::api::Timestamp;
use openseat_types::api::auth::{TOKEN_PREFIX, TokenRequest, TokenResponse};
use openseat_types::api::tokens::{Needed, TokenScope};
use openseat_types::event::Event;
use openseat_types::id::{TokenId, UserId};
use openseat_types::{Error, ErrorCode, Result};
use std::net::IpAddr;

/// How long a token lives when no expiry is given, and a CLI token always.
pub const DEFAULT_TOKEN_LIFE: Millis = 30 * DAY;
pub(crate) const MAX_LABEL_BYTES: usize = 200;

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
    principal.role == ServerRole::Admin && principal.allows(Needed::Admin, None)
}

/// What an event says about a token: never its value or hash.
pub(crate) fn token_detail(token: &Token, owner: &str) -> serde_json::Value {
    serde_json::json!({
        "token": token.id.to_string(),
        "label": token.label,
        "user": owner,
        "scopes": token.scopes,
    })
}

impl<S: Store + Clone + 'static> Auth<S> {
    pub(crate) async fn insert_token(
        &self,
        user: &User,
        label: &str,
        scopes: Vec<TokenScope>,
        expires_at: Millis,
    ) -> Result<IssuedToken> {
        let now = self.now();
        let value = format!("{TOKEN_PREFIX}{}", random_value()?);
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
        };
        self.inner.store.insert_token(&token).await.map_err(db)?;
        Ok(IssuedToken {
            token,
            scopes,
            value,
        })
    }

    /// Creates a token for the actor, or as an administrator for another
    /// user. A token cannot create one with a scope it lacks, and `admin`
    /// is only for accounts with the `admin` role.
    pub async fn create_token(&self, actor: &Principal, new: NewToken) -> Result<IssuedToken> {
        let now = self.now();
        let label = new.label.trim();
        if label.is_empty() || label.len() > MAX_LABEL_BYTES || label.chars().any(char::is_control)
        {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                "Give the token a label of 1 to 200 characters that says what it is for.",
            ));
        }
        if new.scopes.is_empty() {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                "Give the token at least one scope: `read`, `deploy`, `deploy:<space>`, `run`, `run:<space>` or `admin`.",
            ));
        }
        let expires_at = new.expires_at.unwrap_or(now + DEFAULT_TOKEN_LIFE);
        if expires_at <= now {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                "The expiry is in the past. Give a time in the future.",
            ));
        }
        let owner = match new.user {
            Some(other) if other != actor.user.id => {
                if !is_admin(actor) {
                    return Err(forbidden(
                        "Only an administrator may create a token for another user.",
                    ));
                }
                let user = self.inner.store.user(other).await.map_err(db)?;
                user.filter(|u| !u.disabled).ok_or_else(|| {
                    Error::new(
                        ErrorCode::RequestInvalid,
                        "The user does not exist or is disabled.",
                    )
                })?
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
            if *scope == TokenScope::Admin && owner.role != ServerRole::Admin {
                return Err(forbidden(
                    "The scope `admin` is only for users with the `admin` role.",
                ));
            }
        }
        let mut scopes = new.scopes;
        scopes.sort();
        scopes.dedup();
        let issued = self.insert_token(&owner, label, scopes, expires_at).await?;
        self.record(
            self.event_by("token.created", actor)
                .detail(token_detail(&issued.token, &owner.name)),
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
        Ok(tokens.into_iter().filter(|t| !is_change_token(t)).collect())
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
            if user.role != ServerRole::Admin {
                return Err(forbidden(
                    "Only a user with the `admin` role may ask for the `admin` scope. Sign in \
                     without `--admin`.",
                ));
            }
            scopes.push(TokenScope::Admin);
        }
        let label = match request.label.trim() {
            "" => "openseat login",
            label => label,
        };
        let label: String = label
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_LABEL_BYTES / 4)
            .collect();
        let expires_at = self.now() + DEFAULT_TOKEN_LIFE;
        let issued = self.insert_token(&user, &label, scopes, expires_at).await?;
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
