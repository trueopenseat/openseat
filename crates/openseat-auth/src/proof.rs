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
use openseat_types::id::{SessionId, UserId};
use openseat_types::{Error, ErrorCode, Result};
use std::net::IpAddr;

/// The value that [`Auth::prove_for_review`] alone makes: the person has
/// proved who they are for one review. It is spent by
/// [`Principal::with_review_proof`] while that review is performed. It is
/// not stored and changes no session or token (DB-5).
#[derive(Debug)]
pub struct ReviewProof(());

impl Principal {
    /// A copy of this principal for the one performance of a strong review:
    /// its sign-in counts as recent for the handlers that ask for a recent
    /// sign-in. Nothing is written: the session and the tokens keep their
    /// own "signed in at" (DB-5).
    pub fn with_review_proof(&self, _proof: &ReviewProof, now: Millis) -> Principal {
        let mut copy = self.clone();
        copy.signed_in_at = Some(now);
        copy
    }
}

/// What `device` of a [`crate::flow::Reauthentication`] begins with when
/// the sign-in again is for a review, which follows it (D3a4).
pub const REVIEW_PREFIX: &str = "review:";

/// What `device` of a [`crate::flow::Reauthentication`] begins with when the
/// sign-in again is for the dashboard's administrators' reads (D4a): the rest
/// is the id of the sign-in session that the proof is for.
pub const DASHBOARD_PREFIX: &str = "dashboard:";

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

/// What an administrator whose account cannot prove a fresh sign-in on a
/// page is told (DB-18, W-9): administration is done with the command line,
/// and the page does not send them to their provider again.
pub fn cannot_prove_for_dashboard_words() -> Error {
    Error::new(
        ErrorCode::AuthRecentSigninRequired,
        "This account cannot prove a fresh sign-in on a page, so the dashboard cannot show \
         users and groups or change them. Do it with the command line: `openseat login --admin`, \
         then `openseat admin users` or `openseat admin groups`.",
    )
}

/// What an account that cannot prove a fresh sign-in on a page is told
/// (W-9): the stronger changes are made with the command line.
pub fn cannot_prove_words() -> Error {
    Error::new(
        ErrorCode::AuthRecentSigninRequired,
        "This account cannot prove a fresh sign-in on a page, so a change of this kind \
         cannot be made in the browser. Make it with the command line: `openseat login`, \
         then the same command with `openseat` (for example `openseat access`, \
         `openseat addresses` or `openseat integrations`).",
    )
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

/// What a refusal to check a host password here says to the person who
/// prepares a strong review (DB-30 (5)): the account cannot be proved on
/// this connection. An error of the store or of the disk says nothing of
/// that and keeps its own code (DB-31 (6)).
fn host_proof_refused(e: Error) -> Error {
    if matches!(
        e.code,
        ErrorCode::StorageDatabaseUnavailable
            | ErrorCode::StorageDatabaseUnsupported
            | ErrorCode::StorageDatabaseInUse
            | ErrorCode::StorageNoSpace
    ) {
        return e;
    }
    Error::new(
        ErrorCode::AuthRecentSigninRequired,
        format!(
            "This account proves who it is with its host password, which cannot be checked \
             here: {} Make the change with the command line: `openseat login`, then the same \
             command with `openseat`.",
            e.message
        ),
    )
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

    /// Sends the person to sign in again at their provider, for the one
    /// review `review_id` (D3a4). The answer is no sign-in of the session
    /// (DB-5): it is recorded for the review alone, by
    /// [`Auth::prove_review_after_reauthentication`].
    pub async fn begin_review_reauthentication(
        &self,
        user: &User,
        review_id: &str,
        return_to: &str,
        client_addr: IpAddr,
    ) -> Result<crate::accounts::ProviderStart> {
        self.begin_reauthentication(
            user,
            format!("{REVIEW_PREFIX}{review_id}"),
            return_to,
            client_addr,
        )
        .await
    }

    /// The end of that sign-in again: records the proof for the review, if
    /// the provider says the person signed in just now, as the account that
    /// asked, in the session that prepared the review. Gives the review's
    /// id. Nothing about the session or a token changes.
    pub(crate) async fn prove_review_after_reauthentication(
        &self,
        provider: &crate::provider::External,
        identity: &crate::provider::ExternalIdentity,
        reauth: &crate::flow::Reauthentication,
        signed_in: Option<User>,
        session: Option<SessionId>,
    ) -> Result<String> {
        let refused = |why: &str| Error::new(ErrorCode::AuthForbidden, why.to_owned());
        let (user, _) = self
            .checked_reauthentication(provider, identity, reauth, signed_in, "the review's page")
            .await?;
        let gone = || {
            refused(
                "This review was agreed to already, or has run out. Nothing was proved; \
                 prepare the change again.",
            )
        };
        let id = reauth
            .device
            .strip_prefix(REVIEW_PREFIX)
            .ok_or_else(gone)?
            .to_owned();
        let row = self
            .inner
            .store
            .review(&id)
            .await
            .map_err(crate::db)?
            .ok_or_else(gone)?;
        if row.user_id != user.id || session.is_some_and(|s| s != row.session_id) {
            return Err(refused(
                "This review was prepared in another session or by another account. \
                 Nothing was proved.",
            ));
        }
        if !self
            .inner
            .store
            .prove_review(&id, row.session_id, user.id, self.now())
            .await
            .map_err(crate::db)?
        {
            return Err(gone());
        }
        let mut event = Event::new("review.proved", self.now()).actor(user.id, None);
        event.detail = serde_json::json!({ "user": user.name, "review": id });
        self.record(event);
        Ok(id)
    }

    /// Whether `user` can give the proof of a strong review on a page at
    /// all, from a request that came by `transport`: refused now, when the
    /// review is prepared, and not at the button (W-9, DB-30 (5)). An
    /// account that proves with its host password needs a host provider
    /// that works and a connection that may carry a password.
    pub async fn check_can_prove_for_review(
        &self,
        user: &User,
        transport: Transport,
    ) -> Result<()> {
        match self.fresh_way(user).await? {
            FreshWay::Cannot => Err(cannot_prove_words()),
            FreshWay::HostPassword(_) => self
                .check_host_proof_possible(user, transport)
                .await
                .map_err(host_proof_refused),
            FreshWay::Password | FreshWay::Provider(_) => Ok(()),
        }
    }

    /// Checks the proof of the person who agrees to a **strong** review
    /// (D3a4), on the review's page: the password typed on the page, or the
    /// sign-in again at the provider that was recorded for this review at
    /// most five minutes ago. It never reads or writes the session's or a
    /// token's "signed in at" (DB-5), and one proof is for one review: it
    /// names the review's id, the session and the user.
    pub async fn prove_for_review(
        &self,
        actor: &Principal,
        review_id: &str,
        password: Option<&str>,
        client_addr: IpAddr,
        transport: Transport,
    ) -> Result<ReviewProof> {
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
        let mut by = "provider";
        match self.fresh_way(&actor.user).await? {
            FreshWay::Password => {
                by = "password";
                let password = password.ok_or_else(|| again("your password"))?;
                let user = self
                    .check_password(&actor.user.name, password, client_addr)
                    .await?;
                if user.id != actor.user.id {
                    return Err(again("your password"));
                }
            }
            FreshWay::HostPassword(_) => {
                by = "host_password";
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
            FreshWay::Provider(_) => {
                let now = self.now();
                let proved = self
                    .inner
                    .store
                    .review_proof(review_id, session, actor.user.id)
                    .await
                    .map_err(crate::db)?;
                if !proved.is_some_and(|at| at <= now + crate::MINUTE && now - at <= FRESH_PROOF) {
                    return Err(Error::new(
                        ErrorCode::AuthRecentSigninRequired,
                        "Sign in again at your provider for this change, then press the \
                         button within five minutes.",
                    ));
                }
            }
            FreshWay::Cannot => return Err(cannot_prove_words()),
        }
        // A proof at a provider is recorded where the provider's answer
        // is taken; one by password is recorded here (DB-30 (4)).
        if by != "provider" {
            let mut event = Event::new("review.proved", self.now()).actor(actor.user.id, None);
            event.detail =
                serde_json::json!({ "user": actor.user.name, "review": review_id, "by": by });
            self.record(event);
        }
        Ok(ReviewProof(()))
    }

    /// Whether the person can prove who they are for the dashboard's
    /// administrators' reads, by the way the account has (DB-18, DB-24): the
    /// same ways as a strong review. The reason an account cannot, with the
    /// command that does the work instead, is the error.
    pub async fn check_can_prove_for_dashboard(
        &self,
        user: &User,
        transport: Transport,
    ) -> Result<FreshWay> {
        let way = self.fresh_way(user).await?;
        match &way {
            FreshWay::Cannot => Err(cannot_prove_for_dashboard_words()),
            FreshWay::HostPassword(_) => self
                .check_host_proof_possible(user, transport)
                .await
                .map_err(host_proof_refused)
                .map(|()| way),
            FreshWay::Password | FreshWay::Provider(_) => Ok(way),
        }
    }

    /// Records that the person of the sign-in session `actor` came with
    /// proved who they are just now, by the password they typed again
    /// (the account's own, or its host account's). The session keeps going
    /// and so do the dashboard tokens bound to it: they read an
    /// administrator's pages from now for fifteen minutes (C7). Nothing is
    /// recorded for an account that proves by a provider: that is
    /// [`Auth::begin_dashboard_reauthentication`].
    pub async fn prove_dashboard_sign_in(
        &self,
        actor: &Principal,
        password: Option<&str>,
        client_addr: IpAddr,
        transport: Transport,
    ) -> Result<()> {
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
        let by = match self.fresh_way(&actor.user).await? {
            FreshWay::Password => {
                let password = password.ok_or_else(|| again("your password"))?;
                let user = self
                    .check_password(&actor.user.name, password, client_addr)
                    .await?;
                if user.id != actor.user.id {
                    return Err(again("your password"));
                }
                "password"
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
                "host_password"
            }
            FreshWay::Provider(_) => {
                return Err(Error::new(
                    ErrorCode::AuthForbidden,
                    "This account proves who it is at its provider, not by a password here.",
                ));
            }
            FreshWay::Cannot => return Err(cannot_prove_for_dashboard_words()),
        };
        self.record_dashboard_proof(actor.user.id, &actor.user.name, session, self.now(), by)
            .await
    }

    /// Sends the person to sign in again at their provider, to prove who
    /// they are for the dashboard's reads of an administrator, in the
    /// session `session` they are in. The session is the one that goes on:
    /// the answer is recorded on it by
    /// [`Auth::prove_dashboard_after_reauthentication`].
    pub async fn begin_dashboard_reauthentication(
        &self,
        user: &User,
        session: SessionId,
        return_to: &str,
        client_addr: IpAddr,
    ) -> Result<crate::accounts::ProviderStart> {
        self.begin_reauthentication(
            user,
            format!("{DASHBOARD_PREFIX}{session}"),
            return_to,
            client_addr,
        )
        .await
    }

    /// The end of that sign-in again: records the proof on the session the
    /// person started it in, if the provider says they signed in just now,
    /// as the account that asked. Nothing is made: not a session, not a
    /// token.
    pub(crate) async fn prove_dashboard_after_reauthentication(
        &self,
        provider: &crate::provider::External,
        identity: &crate::provider::ExternalIdentity,
        reauth: &crate::flow::Reauthentication,
        signed_in: Option<User>,
        browser_session: Option<SessionId>,
    ) -> Result<()> {
        let refused = |why: &str| Error::new(ErrorCode::AuthForbidden, why.to_owned());
        let (user, signed_in_at) = self
            .checked_reauthentication(provider, identity, reauth, signed_in, "the dashboard")
            .await?;
        let session: SessionId = reauth
            .device
            .strip_prefix(DASHBOARD_PREFIX)
            .and_then(|id| id.parse().ok())
            .ok_or_else(|| refused("This sign-in again was not for the dashboard."))?;
        // The browser that comes back is in the session the proof is for. A
        // provider's answer posted from another site carries no session
        // cookie (SAML): the waiting sign-in, which only this browser's
        // cookie selects, then stands for it.
        if browser_session.is_some_and(|s| s != session) {
            return Err(refused(
                "This sign-in again was started in another session. Nothing was proved.",
            ));
        }
        self.record_dashboard_proof(
            user.id,
            &user.name,
            session,
            signed_in_at.unwrap_or_else(|| self.now()),
            "provider",
        )
        .await
    }

    /// Writes the proof on the session, if the session is the user's, and
    /// records the event.
    async fn record_dashboard_proof(
        &self,
        user: UserId,
        name: &str,
        session: SessionId,
        at: Millis,
        by: &str,
    ) -> Result<()> {
        let live = self
            .inner
            .store
            .prove_session(session, user, at)
            .await
            .map_err(crate::db)?;
        if !live {
            return Err(Error::new(
                ErrorCode::AuthForbidden,
                "The session this sign-in was for is over. Open the dashboard again.",
            ));
        }
        let mut event = Event::new("dashboard.fresh_sign_in", self.now()).actor(user, None);
        event.detail = serde_json::json!({ "user": name, "by": by });
        self.record(event);
        Ok(())
    }

    /// Whether the actor's user signed in again at the provider for this
    /// review in the last five minutes, in this session.
    pub async fn has_review_proof(&self, actor: &Principal, review_id: &str) -> bool {
        let Some(session) = actor.session else {
            return false;
        };
        let now = self.now();
        matches!(
            self.inner
                .store
                .review_proof(review_id, session, actor.user.id)
                .await,
            Ok(Some(at)) if at <= now + crate::MINUTE && now - at <= FRESH_PROOF
        )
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

#[cfg(test)]
mod host_proof_tests {
    use super::*;
    use openseat_store::repo::StoreError;

    /// DB-31 (6): an error of the store is not reported as a missing
    /// sign-in; a host that cannot check a password is.
    #[test]
    fn a_store_error_keeps_its_own_code_when_a_host_proof_is_checked() {
        let down: Error = StoreError::Unavailable("down".into()).into();
        assert_eq!(
            host_proof_refused(down).code,
            ErrorCode::StorageDatabaseUnavailable
        );
        let full: Error = StoreError::NoSpace.into();
        assert_eq!(host_proof_refused(full).code, ErrorCode::StorageNoSpace);
        let plain = Error::new(ErrorCode::RequestInvalid, "Host passwords need HTTPS.");
        let refused = host_proof_refused(plain);
        assert_eq!(refused.code, ErrorCode::AuthRecentSigninRequired);
        assert!(refused.message.contains("Host passwords need HTTPS."));
    }
}
