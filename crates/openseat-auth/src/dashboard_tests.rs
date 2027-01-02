//! The dashboard's token: the exchange, the renewal, and its end with the
//! session (design `dashboard.md`, §4).

use crate::dashboard::{DashboardAuthorized, REPLACED_GRACE, TOKEN_LIFE, challenge_of};
use crate::session::{CODE_LIFE, SESSION_IDLE};
use crate::testing::*;
use crate::{MINUTE, Principal};
use openseat_store::model::ServerRole;
use openseat_store::repo::{SessionRepo, TokenRepo, UserRepo};
use openseat_types::ErrorCode;
use openseat_types::api::tokens::{TokenForm, TokenScope};

const A: &str = "192.0.2.1";

/// A secret as the dashboard makes it: 43 characters of base64url.
fn secret(n: u8) -> String {
    format!("{:0>43}", format!("secret-{n}"))
}

/// The code the Hub gives a browser that holds `session`.
async fn code(hub: &Hub, session: &str, secret: &str) -> String {
    match hub
        .auth
        .authorize_dashboard(Some(session), &challenge_of(secret))
        .await
        .unwrap()
    {
        DashboardAuthorized::Code(code) => code,
        other => panic!("{other:?}"),
    }
}

/// A token for a new session of `name`, with the secret that made it.
pub(crate) async fn token_for(
    hub: &Hub,
    name: &str,
) -> (String, crate::dashboard::IssuedDashboard) {
    let session = hub.sign_in(name).await;
    let secret = secret(1);
    let code = code(hub, &session.value, &secret).await;
    let issued = hub
        .auth
        .exchange_dashboard_code(&code, &secret)
        .await
        .unwrap();
    (session.value, issued)
}

async fn who(hub: &Hub, value: &str) -> Result<Principal, openseat_types::Error> {
    hub.auth.authenticate_bearer(value, Some(addr(A))).await
}

#[tokio::test]
async fn the_exchange_gives_a_token_of_the_dashboard_form_bound_to_the_session() {
    let hub = hub().await;
    hub.user("alice", ServerRole::Publisher).await;
    let (_, issued) = token_for(&hub, "alice").await;
    assert!(issued.value.starts_with("osd_"));
    assert_eq!(issued.expires_at - hub.now(), TOKEN_LIFE);
    let p = who(&hub, &issued.value).await.unwrap();
    assert!(p.is_dashboard());
    // It is no session and no sign-in in person.
    assert_eq!(p.session, None);
    assert_eq!(p.signed_in_at, None);
    assert_eq!(p.session_signed_in_at, None);
    assert!(p.require_recent_sign_in(hub.now()).is_err());
    assert!(p.require_fresh_session_proof(hub.now()).is_err());
    assert_eq!(
        p.scopes,
        Some(vec![TokenScope::Read.into(), TokenScope::RUN.into()])
    );
    // Only the hash is stored, in a token of its own form, and the user's
    // list of tokens leaves it out.
    let stored = hub
        .store
        .token_by_hash(&openseat_secrets::token_hash(&issued.value))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.form, TokenForm::Dashboard);
    assert!(!stored.interactive && stored.signed_in_at.is_none());
    let admin = hub.user("root", ServerRole::Admin).await;
    let admin = hub.principal(&admin).await;
    let alice = hub.store.user_by_name("alice").await.unwrap().unwrap();
    let listed = hub.auth.list_tokens(&admin, Some(alice.id)).await.unwrap();
    assert!(listed.is_empty(), "{listed:?}");
}

#[tokio::test]
async fn a_code_works_once_with_its_secret_and_for_a_minute() {
    let hub = hub().await;
    hub.user("alice", ServerRole::Publisher).await;
    let session = hub.sign_in("alice").await;
    let s = secret(1);

    // Without a session the browser is sent to sign in; a challenge that
    // is no digest is refused.
    let none = hub
        .auth
        .authorize_dashboard(None, &challenge_of(&s))
        .await
        .unwrap();
    assert_eq!(none, DashboardAuthorized::SignInRequired);
    let bad = hub
        .auth
        .authorize_dashboard(Some(&session.value), "short")
        .await
        .unwrap_err();
    assert_eq!(bad.code, ErrorCode::RequestInvalid);

    // The wrong secret fails, and the code is gone for the right one too.
    let c = code(&hub, &session.value, &s).await;
    let e = hub
        .auth
        .exchange_dashboard_code(&c, &secret(2))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthForbidden);
    let e = hub.auth.exchange_dashboard_code(&c, &s).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthForbidden);

    // Once, with the right secret.
    let c = code(&hub, &session.value, &s).await;
    hub.auth.exchange_dashboard_code(&c, &s).await.unwrap();
    assert!(hub.auth.exchange_dashboard_code(&c, &s).await.is_err());

    // Not after a minute, and not a code that was never given.
    let c = code(&hub, &session.value, &s).await;
    hub.clock.advance(CODE_LIFE);
    assert!(hub.auth.exchange_dashboard_code(&c, &s).await.is_err());
    assert!(
        hub.auth
            .exchange_dashboard_code(&"x".repeat(43), &s)
            .await
            .is_err()
    );
    // A secret that is no secret.
    let session = hub.sign_in("alice").await;
    let c = code(&hub, &session.value, &s).await;
    assert!(hub.auth.exchange_dashboard_code(&c, "short").await.is_err());
    // The codes of a session end with it.
    let c = code(&hub, &session.value, &s).await;
    let id = hub
        .store
        .session_by_hash(&openseat_secrets::token_hash(&session.value))
        .await
        .unwrap()
        .unwrap()
        .id;
    hub.store.delete_session(id).await.unwrap();
    assert!(hub.auth.exchange_dashboard_code(&c, &s).await.is_err());
}

#[tokio::test]
async fn a_renewal_replaces_the_token_and_a_use_of_the_old_one_after_the_grace_ends_them_all() {
    let hub = hub().await;
    hub.user("alice", ServerRole::Publisher).await;
    let (_, first) = token_for(&hub, "alice").await;
    hub.clock.advance(9 * MINUTE);
    let second = hub
        .auth
        .renew_dashboard_token(&first.value, Some(addr(A)))
        .await
        .unwrap();
    assert_ne!(first.value, second.value);
    assert_eq!(second.expires_at - hub.now(), TOKEN_LIFE);
    who(&hub, &second.value).await.unwrap();

    // The calls in flight at the renewal go through, for 30 seconds: that
    // is no sign of a copy (DB-25 (1)).
    hub.clock.advance(REPLACED_GRACE);
    who(&hub, &first.value).await.unwrap();
    who(&hub, &second.value).await.unwrap();
    assert_eq!(hub.events.count("dashboard.token_reused"), 0);
    // DB-27 (3): a second renewal with the replaced token, even inside the
    // grace, is use of a replaced token: it ends every token of the
    // session and is recorded once.
    let e = hub
        .auth
        .renew_dashboard_token(&first.value, Some(addr(A)))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthInvalidCredentials);
    assert_eq!(hub.events.count("dashboard.token_reused"), 1);
    assert!(who(&hub, &second.value).await.is_err());
    assert!(who(&hub, &first.value).await.is_err());
    // A later use of either gives nothing and records nothing more.
    hub.clock.advance(1000);
    assert!(who(&hub, &first.value).await.is_err());
    assert_eq!(hub.events.count("dashboard.token_reused"), 1);
    let e = hub
        .auth
        .renew_dashboard_token(&second.value, Some(addr(A)))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthInvalidCredentials);
    // No value of a token is in what was recorded.
    let text = hub.events.text();
    assert!(!text.contains(&first.value) && !text.contains(&second.value));
}

#[tokio::test]
async fn the_old_token_after_the_grace_is_a_sign_of_a_copy() {
    let hub = hub().await;
    hub.user("alice", ServerRole::Publisher).await;
    let (_, first) = token_for(&hub, "alice").await;
    let second = hub
        .auth
        .renew_dashboard_token(&first.value, Some(addr(A)))
        .await
        .unwrap();
    hub.clock.advance(REPLACED_GRACE + 1000);
    let e = who(&hub, &first.value).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthInvalidCredentials);
    assert_eq!(hub.events.count("dashboard.token_reused"), 1);
    // The successor ended with it.
    assert!(who(&hub, &second.value).await.is_err());
}

#[tokio::test]
async fn a_stream_opened_with_a_replaced_token_ends_with_the_grace_and_ends_nothing() {
    // DB-27 (2): no theft, no way to keep a replaced token alive.
    let hub = hub().await;
    hub.user("alice", ServerRole::Publisher).await;
    let (_, first) = token_for(&hub, "alice").await;
    let second = hub
        .auth
        .renew_dashboard_token(&first.value, Some(addr(A)))
        .await
        .unwrap();
    let replaced_at = hub.now();
    hub.clock.advance(10 * 1000);
    assert!(
        hub.auth
            .authenticate_bearer_again(&first.value, Some(addr(A)), Some(replaced_at))
            .await
            .is_ok()
    );
    hub.clock.advance(REPLACED_GRACE);
    let e = hub
        .auth
        .authenticate_bearer_again(&first.value, Some(addr(A)), Some(replaced_at))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthInvalidCredentials);
    assert_eq!(hub.events.count("dashboard.token_reused"), 0);
    // The successor lives.
    who(&hub, &second.value).await.unwrap();
}

#[tokio::test]
async fn a_followed_stream_keeps_the_token_it_was_opened_with_across_renewals() {
    let hub = hub().await;
    hub.user("alice", ServerRole::Publisher).await;
    let (session, first) = token_for(&hub, "alice").await;
    // The tab renews every nine minutes; the stream checks again with the
    // token it was opened with, long after the grace and the token's life.
    let mut current = first.value.clone();
    let mut token = None;
    for _ in 0..3 {
        hub.clock.advance(9 * MINUTE);
        let renewed = hub
            .auth
            .renew_dashboard_token(&current, Some(addr(A)))
            .await
            .unwrap();
        current = renewed.value.clone();
        token = Some(renewed);
        assert!(
            hub.auth
                .authenticate_bearer_again(&first.value, Some(addr(A)), None)
                .await
                .is_ok()
        );
    }
    assert_eq!(hub.events.count("dashboard.token_reused"), 0);
    who(&hub, &token.unwrap().value).await.unwrap();
    // It is no pass for a request any more (it expired long ago).
    assert!(who(&hub, &first.value).await.is_err());
    // And with the session gone the stream goes.
    let id = hub
        .store
        .session_by_hash(&openseat_secrets::token_hash(&session))
        .await
        .unwrap()
        .unwrap()
        .id;
    hub.auth.sign_out(id).await.unwrap();
    assert!(
        hub.auth
            .authenticate_bearer_again(&first.value, Some(addr(A)), None)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn two_renewals_of_one_token_end_every_token_of_the_session() {
    // DB-27 (3): the second one is use of a replaced token, a lost race
    // as well as a late one.
    let hub = hub().await;
    hub.user("alice", ServerRole::Publisher).await;
    let (_, first) = token_for(&hub, "alice").await;
    let one = hub
        .auth
        .renew_dashboard_token(&first.value, Some(addr(A)))
        .await
        .unwrap();
    let two = hub
        .auth
        .renew_dashboard_token(&first.value, Some(addr(A)))
        .await;
    assert!(two.is_err());
    assert!(who(&hub, &one.value).await.is_err());
    assert_eq!(hub.events.count("dashboard.token_reused"), 1);
}

#[tokio::test]
async fn a_code_that_the_session_asked_for_is_no_use_of_the_session() {
    let hub = hub().await;
    hub.user("alice", ServerRole::Publisher).await;
    let session = hub.sign_in("alice").await;
    let before = hub
        .store
        .session_by_hash(&openseat_secrets::token_hash(&session.value))
        .await
        .unwrap()
        .unwrap();
    hub.clock.advance(10 * MINUTE);
    code(&hub, &session.value, &secret(1)).await;
    let after = hub
        .store
        .session_by_hash(&openseat_secrets::token_hash(&session.value))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.last_seen_at, before.last_seen_at);
    assert_eq!(after.expires_at, before.expires_at);
}

#[tokio::test]
async fn a_renewal_is_no_activity_of_the_session() {
    let hub = hub().await;
    hub.user("alice", ServerRole::Publisher).await;
    let (session, mut token) = token_for(&hub, "alice").await;
    let before = hub
        .store
        .session_by_hash(&openseat_secrets::token_hash(&session))
        .await
        .unwrap()
        .unwrap();
    // A tab left open renews every nine minutes, and uses the token.
    let mut renewed = 0;
    while hub.now() - before.created_at < SESSION_IDLE - 10 * MINUTE {
        hub.clock.advance(9 * MINUTE);
        token = hub
            .auth
            .renew_dashboard_token(&token.value, Some(addr(A)))
            .await
            .unwrap();
        who(&hub, &token.value).await.unwrap();
        renewed += 1;
    }
    assert!(renewed > 10);
    let after = hub
        .store
        .session_by_hash(&openseat_secrets::token_hash(&session))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.last_seen_at, before.last_seen_at);
    assert_eq!(after.expires_at, before.expires_at);
    // The session ends at its idle limit, and the token with it, though
    // the token was not yet old.
    while hub.now() < before.expires_at - 5 * MINUTE {
        hub.clock.advance(MINUTE);
    }
    assert!(who(&hub, &token.value).await.is_ok());
    hub.clock.advance(5 * MINUTE);
    assert!(who(&hub, &token.value).await.is_err());
    assert!(
        hub.auth
            .renew_dashboard_token(&token.value, Some(addr(A)))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_token_never_outlives_the_session_it_was_made_for() {
    let hub = hub().await;
    hub.user("alice", ServerRole::Publisher).await;
    let (session, _) = token_for(&hub, "alice").await;
    let stored = hub
        .store
        .session_by_hash(&openseat_secrets::token_hash(&session))
        .await
        .unwrap()
        .unwrap();
    // Close to the end of the session, the token's life is the rest of it.
    hub.clock.advance(stored.expires_at - hub.now() - MINUTE);
    let code = code(&hub, &session, &secret(3)).await;
    // (Making the code touched the session; ask for its end again.)
    let stored = hub
        .store
        .session_by_hash(&openseat_secrets::token_hash(&session))
        .await
        .unwrap()
        .unwrap();
    let issued = hub
        .auth
        .exchange_dashboard_code(&code, &secret(3))
        .await
        .unwrap();
    assert!(issued.expires_at <= stored.expires_at);
}

#[tokio::test]
async fn a_token_ends_with_its_session_when_the_user_signs_out() {
    let hub = hub().await;
    hub.user("alice", ServerRole::Publisher).await;
    let (session, issued) = token_for(&hub, "alice").await;
    who(&hub, &issued.value).await.unwrap();
    let id = hub
        .store
        .session_by_hash(&openseat_secrets::token_hash(&session))
        .await
        .unwrap()
        .unwrap()
        .id;
    hub.auth.sign_out(id).await.unwrap();
    assert_eq!(
        who(&hub, &issued.value).await.unwrap_err().code,
        ErrorCode::AuthInvalidCredentials
    );
    assert!(
        hub.auth
            .renew_dashboard_token(&issued.value, Some(addr(A)))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn signing_out_the_others_ends_their_dashboard_tokens_and_keeps_this_session_s() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let (kept, mine) = token_for(&hub, "alice").await;
    let (_, other) = token_for(&hub, "alice").await;
    let kept_id = hub
        .store
        .session_by_hash(&openseat_secrets::token_hash(&kept))
        .await
        .unwrap()
        .unwrap()
        .id;
    hub.auth
        .end_sessions(alice.id, Some(kept_id))
        .await
        .unwrap();
    who(&hub, &mine.value).await.unwrap();
    assert!(who(&hub, &other.value).await.is_err());
}

/// DB-32 (3): ending a session on the sessions page ends that session's
/// dashboard tokens, and the tokens of the others stay; signing out the
/// others ends theirs and keeps this session's.
#[tokio::test]
async fn ending_a_session_on_the_sessions_page_ends_its_dashboard_tokens() {
    let hub = hub().await;
    hub.user("alice", ServerRole::Publisher).await;
    hub.user("bob", ServerRole::Publisher).await;
    let (here_value, here) = token_for(&hub, "alice").await;
    let (there_value, there) = token_for(&hub, "alice").await;
    let (third_value, third) = token_for(&hub, "alice").await;
    let (_, strangers) = token_for(&hub, "bob").await;
    let session_of = |value: String| {
        let hub = &hub;
        async move {
            hub.auth
                .authenticate_session(&value, Some(addr(A)))
                .await
                .unwrap()
        }
    };
    let here_session = session_of(here_value).await;
    let there_session = session_of(there_value).await;
    let third_session = session_of(third_value).await;

    hub.auth
        .sign_out_own_session(&here_session, there_session.session.unwrap())
        .await
        .unwrap();
    assert_eq!(
        who(&hub, &there.value).await.unwrap_err().code,
        ErrorCode::AuthInvalidCredentials
    );
    assert!(
        hub.auth
            .renew_dashboard_token(&there.value, Some(addr(A)))
            .await
            .is_err()
    );
    who(&hub, &here.value).await.unwrap();
    who(&hub, &third.value).await.unwrap();
    who(&hub, &strangers.value).await.unwrap();

    hub.auth
        .sign_out_other_sessions(&here_session)
        .await
        .unwrap();
    assert!(who(&hub, &third.value).await.is_err());
    who(&hub, &here.value).await.unwrap();
    who(&hub, &strangers.value).await.unwrap();
    let _ = third_session;
}

#[tokio::test]
async fn a_disabled_user_s_token_stops_within_the_cache_delay() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let (_, issued) = token_for(&hub, "alice").await;
    who(&hub, &issued.value).await.unwrap();
    let mut row = hub.store.user(alice.id).await.unwrap().unwrap();
    row.disabled = true;
    hub.store.update_user(&row).await.unwrap();
    // A token of the session ends with the session's user at once for a
    // renewal, and for a request when the cache entry of the user ends.
    assert!(
        hub.auth
            .renew_dashboard_token(&issued.value, Some(addr(A)))
            .await
            .is_err()
    );
    hub.auth.cache().invalidate_user(alice.id);
    assert!(who(&hub, &issued.value).await.is_err());
}

#[tokio::test]
async fn a_changed_password_ends_the_dashboard_tokens_of_every_session() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let (session, issued) = token_for(&hub, "alice").await;
    let keep = hub
        .store
        .session_by_hash(&openseat_secrets::token_hash(&session))
        .await
        .unwrap()
        .unwrap()
        .id;
    hub.auth
        .change_password(
            alice.id,
            PASSWORD,
            "another long password",
            Some(keep),
            addr(A),
        )
        .await
        .unwrap();
    assert!(who(&hub, &issued.value).await.is_err());
}

#[tokio::test]
async fn the_token_makes_no_token_and_no_extension_takes_it() {
    use crate::token::NewToken;
    let hub = hub().await;
    hub.user("alice", ServerRole::Publisher).await;
    let (_, issued) = token_for(&hub, "alice").await;
    let p = who(&hub, &issued.value).await.unwrap();
    let new = || NewToken {
        label: "copy".into(),
        scopes: vec![TokenScope::Read.into()],
        expires_at: None,
        user: None,
    };
    let e = hub.auth.create_token(&p, new()).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthReviewRequired);
    let e = hub.auth.make_token(&p, new()).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthReviewRequired);
    // The extensions' own look-up refuses it, with or without their mark.
    for via in [true, false] {
        let e = hub
            .auth
            .authenticate_key(&issued.value, via, Some(addr(A)))
            .await
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::AuthInvalidCredentials);
    }
    // And the form is never made by the ordinary path.
    let alice = hub.store.user_by_name("alice").await.unwrap().unwrap();
    let e = hub
        .auth
        .insert_token_of(
            TokenForm::Dashboard,
            &alice,
            "x",
            vec![TokenScope::Read.into()],
            hub.now() + MINUTE,
            crate::token::MadeBy::Request,
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::RequestInvalid);
}

#[tokio::test]
async fn an_administrator_s_reads_need_a_sign_in_by_proof_within_fifteen_minutes() {
    let hub = hub().await;
    hub.user("root", ServerRole::Admin).await;
    let (_, issued) = token_for(&hub, "root").await;
    let p = who(&hub, &issued.value).await.unwrap();
    assert!(p.has_fresh_dashboard_sign_in(hub.now()));
    hub.clock.advance(15 * MINUTE);
    assert!(p.has_fresh_dashboard_sign_in(hub.now()));
    hub.clock.advance(MINUTE);
    assert!(!p.has_fresh_dashboard_sign_in(hub.now()));
    // A principal that is not a dashboard's never has it.
    let session = hub.sign_in("root").await;
    let cookie = hub
        .auth
        .authenticate_session(&session.value, Some(addr(A)))
        .await
        .unwrap();
    assert!(!cookie.has_fresh_dashboard_sign_in(hub.now()));
}
