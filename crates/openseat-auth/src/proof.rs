//! The fresh proof that making a token needs (DB-17, DB-18).
//!
//! A sign-in session is a cookie, and a cookie can be stolen. So a token
//! is made with a session only when the person proved who they are just
//! now: the account's password typed again on the page, or a sign-in again
//! at the provider that is not older than five minutes. The same rule
//! holds in the API for a caller that is a session: its sign-in must be
//! at most five minutes old. A caller that is a token is not asked for it
//! here; the rules of the token's own scopes already hold for it.

use crate::pam::Transport;
use crate::{Auth, Principal};
use openseat_store::model::{Millis, User};
use openseat_store::repo::Store;
use openseat_types::event::Event;
use openseat_types::id::UserId;
use openseat_types::{Error, ErrorCode, Result};
use std::net::IpAddr;

/// How old a proof may be: five minutes.
pub const FRESH_PROOF: Millis = crate::device::FRESH_SIGN_IN;

/// How an account proves who it is again, on a page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FreshWay {
    /// With the account's local password, typed again.
    Password,
    /// With the password of the host account of this name, typed again.
    HostPassword(String),
    /// By signing in again at the provider of this name, which the
    /// operator has set to give a fresh sign-in.
    Provider(String),
    /// It cannot: the Hub has no way to check a sign-in again for this
    /// account. The command line is the way, with `openseat login`.
    Cannot,
}

/// What [`Auth::prove_fresh`] gives when the person proved who they are.
/// Only that call makes one, for one user. A token call takes it by
/// value: one proof makes one token.
#[derive(Debug)]
pub struct FreshProof {
    user: UserId,
}

impl Principal {
    /// Whether the credential is a sign-in session whose person signed in
    /// at most five minutes ago.
    pub fn has_fresh_session_proof(&self, now: Millis) -> bool {
        self.session.is_some()
            && self
                .session_signed_in_at
                .is_some_and(|at| at <= now + crate::MINUTE && now - at <= FRESH_PROOF)
    }

    /// Whether the credential is a sign-in session that began at most five
    /// minutes ago, by proof or by an ordinary sign-in through a provider.
    /// This is the rule for approving a command-line sign-in below the
    /// `admin` scope (DB-23): a thief of the cookie does not hold the
    /// provider's.
    pub fn has_recent_session(&self, now: Millis) -> bool {
        self.session.is_some()
            && self
                .session_signed_in_at
                .or(self.session_started_at)
                .is_some_and(|at| at <= now + crate::MINUTE && now - at <= FRESH_PROOF)
    }

    /// Refuses, with `auth.recent_signin_required`, unless the credential
    /// is a sign-in session whose person signed in at most five minutes
    /// ago.
    pub fn require_fresh_session_proof(&self, now: Millis) -> Result<()> {
        if self.has_fresh_session_proof(now) {
            return Ok(());
        }
        Err(Error::new(
            ErrorCode::AuthRecentSigninRequired,
            "A browser sign-in makes a token only within five minutes of the person proving who \
             they are. Make the token on the Tokens page of your account, which asks for your \
             password again, or use `openseat tokens create` after `openseat login`.",
        ))
    }
}

impl<S: Store + Clone + 'static> Auth<S> {
    /// How `user` proves who they are again on a page: by the order of
    /// the device flow's approval. A provider counts only when the
    /// operator set `fresh_sign_in` on it.
    pub async fn fresh_way(&self, user: &User) -> Result<FreshWay> {
        if self.local_password_usable(user) {
            return Ok(FreshWay::Password);
        }
        if let Some(provider) = self.reauthentication_provider(user).await? {
            return Ok(FreshWay::Provider(provider.config.name.clone()));
        }
        Ok(match self.host_identity_of(user).await? {
            Some((_, name)) => FreshWay::HostPassword(name),
            None => FreshWay::Cannot,
        })
    }

    /// Checks the proof of the person who makes a token, or whatever else
    /// needs one, on a page. `password` is what they typed again. A
    /// session that came back from a sign-in at the provider needs none:
    /// that sign-in is the proof, if it is at most five minutes old.
    pub async fn prove_fresh(
        &self,
        actor: &Principal,
        password: Option<&str>,
        client_addr: IpAddr,
        transport: Transport,
    ) -> Result<FreshProof> {
        let Some(session) = actor.session else {
            return Err(Error::new(
                ErrorCode::AuthForbidden,
                "Only a person signed in with a browser proves who they are again here.",
            ));
        };
        let password = password.filter(|p| !p.is_empty());
        let again = |what: &str| {
            Error::new(
                ErrorCode::AuthInvalidCredentials,
                format!("Type {what} again to go on."),
            )
        };
        match self.fresh_way(&actor.user).await? {
            FreshWay::Password => {
                let password = password.ok_or_else(|| again("your password"))?;
                let user = self
                    .check_password(&actor.user.name, password, client_addr)
                    .await?;
                if user.id != actor.user.id {
                    return Err(again("your password"));
                }
            }
            FreshWay::HostPassword(_) => {
                let password =
                    password.ok_or_else(|| again("the password of your host account"))?;
                self.check_host_password_again(
                    &actor.user,
                    password,
                    client_addr,
                    transport,
                    Some(session),
                )
                .await?;
            }
            FreshWay::Provider(_) => actor.require_fresh_session_proof(self.now())?,
            FreshWay::Cannot => {
                return Err(Error::new(
                    ErrorCode::AuthRecentSigninRequired,
                    "This account cannot prove a fresh sign-in on a page. Use the command line: \
                     `openseat login`, then `openseat tokens create`.",
                ));
            }
        }
        Ok(FreshProof {
            user: actor.user.id,
        })
    }

    /// Creates a token for the actor after [`Auth::prove_fresh`]. For a
    /// token of the actor's own user only: it never makes one for another
    /// user, which is for administrators with their tokens.
    pub async fn create_token_proved(
        &self,
        actor: &Principal,
        new: crate::token::NewToken,
        proof: FreshProof,
    ) -> Result<crate::token::IssuedToken> {
        if proof.user != actor.user.id || new.user.is_some_and(|other| other != actor.user.id) {
            return Err(Error::new(
                ErrorCode::AuthForbidden,
                "A token is made on a page for the person who proved who they are, and no one \
                 else.",
            ));
        }
        self.make_token(actor, new).await
    }

    /// Ends every session of the actor's user but the one the request came
    /// with. API tokens stay.
    pub async fn sign_out_other_sessions(&self, actor: &Principal) -> Result<()> {
        let Some(keep) = actor.session else {
            return Err(Error::new(
                ErrorCode::AuthForbidden,
                "Only a person signed in with a browser can sign out the other sessions.",
            ));
        };
        self.end_sessions(actor.user.id, Some(keep)).await?;
        self.end_unclaimed_approvals(actor.user.id).await?;
        let mut event =
            Event::new("sign_out.others", self.now()).actor(actor.user.id, actor.source_addr);
        event.detail = serde_json::json!({ "user": actor.user.name });
        self.record(event);
        Ok(())
    }

    /// Whether the account has a local password the Hub may check: it has
    /// one, it is not a one-time password, and `auth.local` lets the
    /// account sign in with it. Without this the account is treated as
    /// having no password (DB-24).
    pub fn local_password_usable(&self, user: &User) -> bool {
        user.password_hash.is_some()
            && !user.must_change_password
            && (self.inner.config.local == openseat_types::config::LocalSignIn::All
                || user.role == openseat_store::model::ServerRole::Admin)
    }

    /// As [`Auth::create_connect_token`], for a page that checked the
    /// proof with [`Auth::prove_fresh`].
    pub async fn create_connect_token_proved(
        &self,
        actor: &Principal,
        new: crate::token::NewToken,
        proof: FreshProof,
    ) -> Result<crate::token::IssuedToken> {
        if proof.user != actor.user.id {
            return Err(Error::new(
                ErrorCode::AuthForbidden,
                "A token is made on a page for the person who proved who they are, and no one \
                 else.",
            ));
        }
        self.create_connect_token(actor, new, |_, _| Ok(())).await
    }
}
