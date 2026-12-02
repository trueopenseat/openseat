//! Behaviour over a real database: the acceptance tests G-4 and the
//! auth side of G-5, tokens, account changes, and the access cache.

use crate::admin::UserChange;
use crate::cache::{AccessCache, TokenLookup};
use crate::session::{Authorized, CODE_LIFE, CookieKind, Cookies, SESSION_IDLE, SESSION_MAX};
use crate::testing::*;
use crate::token::NewToken;
use crate::{DAY, HOUR, MINUTE, SECOND};
use openseat_store::model::{Principal as RulePrincipal, ServerRole, SpaceRole};
use openseat_store::repo::{SessionRepo, SpaceRepo, TokenRepo, UserRepo};
use openseat_types::ErrorCode;
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::api::tokens::{Needed, TokenScope};
use openseat_types::id::SpaceId;
use openseat_types::ports::{
    AccessDecision, AuthCode, ContentSessionValue, Credential, ReturnPath, SignPurpose, StateValue,
    TokenValue, Visitor,
};
use openseat_types::project::Visibility;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

const A: &str = "192.0.2.1";
const B: &str = "198.51.100.7";

// ---------------------------------------------------------------- G-4 ----

#[tokio::test]
async fn a_correct_password_yields_a_session_and_a_wrong_one_is_refused() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;

    let signed_in = hub.auth.sign_in("alice", PASSWORD, addr(A)).await.unwrap();
    assert_eq!(signed_in.user.id, alice.id);
    assert_eq!(signed_in.value.len(), 43);
    // Only the hash of the value is stored.
    let stored = hub
        .store
        .session(signed_in.session.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.value_hash,
        openseat_secrets::token_hash(&signed_in.value)
    );
    assert_ne!(stored.value_hash, signed_in.value);

    let principal = hub
        .auth
        .authenticate_session(&signed_in.value, None)
        .await
        .unwrap();
    assert_eq!(principal.user.id, alice.id);
    assert_eq!(principal.role, ServerRole::Publisher);
    assert_eq!(principal.session, Some(signed_in.session.id));
    assert_eq!(principal.scopes, None);

    // Every sign-in gets a new value.
    let again = hub.auth.sign_in("alice", PASSWORD, addr(A)).await.unwrap();
    assert_ne!(again.value, signed_in.value);

    let wrong = hub
        .auth
        .sign_in("alice", "not the password", addr(A))
        .await
        .unwrap_err();
    assert_eq!(wrong.code, ErrorCode::AuthInvalidCredentials);
    // An unknown account is refused in the same words.
    let unknown = hub
        .auth
        .sign_in("nobody", PASSWORD, addr(A))
        .await
        .unwrap_err();
    assert_eq!(unknown, wrong);
    for value in ["", "x", &"a".repeat(43), &signed_in.value[1..]] {
        let err = hub
            .auth
            .authenticate_session(value, None)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
    }

    assert_eq!(hub.events.count("sign_in.succeeded"), 2);
    assert_eq!(hub.events.count("sign_in.failed"), 2);
    let text = hub.events.text();
    assert!(!text.contains(PASSWORD) && !text.contains("not the password"));
    assert!(!text.contains(&signed_in.value));
    // A name that is not an account's may be a mistyped password.
    assert!(!text.contains("nobody"));
}

#[tokio::test]
async fn the_sixth_failure_in_a_row_is_throttled_and_another_address_signs_in_at_once() {
    let hub = hub().await;
    hub.user("alice", ServerRole::Publisher).await;

    for n in 1..=5 {
        let err = hub
            .auth
            .sign_in("alice", "wrong", addr(A))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthInvalidCredentials, "failure {n}");
    }
    let sixth = hub
        .auth
        .sign_in("alice", "wrong", addr(A))
        .await
        .unwrap_err();
    assert_eq!(sixth.code, ErrorCode::AuthThrottled);
    // Even the right password waits out the delay from that address.
    let delayed = hub
        .auth
        .sign_in("alice", PASSWORD, addr(A))
        .await
        .unwrap_err();
    assert_eq!(delayed.code, ErrorCode::AuthThrottled);
    assert!(hub.events.count("sign_in.throttled") >= 2);

    // The account is not locked: another address signs in at once.
    hub.auth.sign_in("alice", PASSWORD, addr(B)).await.unwrap();

    // After the delay the right password works and clears the count.
    hub.clock.advance(SECOND);
    hub.auth.sign_in("alice", PASSWORD, addr(A)).await.unwrap();
    for _ in 1..=5 {
        let err = hub
            .auth
            .sign_in("alice", "wrong", addr(A))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
    }
}

#[tokio::test]
async fn the_delay_doubles_with_each_further_failure_up_to_five_minutes() {
    let hub = hub().await;
    hub.user("alice", ServerRole::Publisher).await;
    for _ in 1..=5 {
        hub.auth
            .sign_in("alice", "wrong", addr(A))
            .await
            .unwrap_err();
    }
    let mut expected = SECOND;
    for _ in 0..12 {
        // One millisecond before the delay ends, nothing is tried.
        hub.clock.advance(expected - 1);
        let early = hub
            .auth
            .sign_in("alice", PASSWORD, addr(A))
            .await
            .unwrap_err();
        assert_eq!(early.code, ErrorCode::AuthThrottled);
        hub.clock.advance(1);
        let failed = hub
            .auth
            .sign_in("alice", "wrong", addr(A))
            .await
            .unwrap_err();
        assert_eq!(failed.code, ErrorCode::AuthThrottled);
        expected = (expected * 2).min(5 * MINUTE);
        assert_eq!(
            failed.detail.unwrap()["retry_after_seconds"],
            expected / SECOND
        );
    }
    assert_eq!(expected, 5 * MINUTE);
    hub.clock.advance(5 * MINUTE);
    hub.auth.sign_in("alice", PASSWORD, addr(A)).await.unwrap();
}

#[tokio::test]
async fn an_unknown_account_is_throttled_like_a_real_one() {
    let hub = hub().await;
    for _ in 1..=5 {
        let err = hub
            .auth
            .sign_in("ghost", "wrong", addr(A))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
    }
    let err = hub
        .auth
        .sign_in("ghost", "wrong", addr(A))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthThrottled);
}

#[tokio::test]
async fn an_account_with_a_one_time_password_can_do_nothing_but_change_it() {
    let hub = hub().await;
    let admin = hub.user("root", ServerRole::Admin).await;
    let admin = hub.principal(&admin).await;
    let created = hub
        .auth
        .create_user(
            &admin,
            "bob",
            Some("bob@example.com"),
            ServerRole::Publisher,
        )
        .await
        .unwrap();
    let otp = created.password.clone();
    assert!(created.user.must_change_password);
    assert_eq!(created.expires_at, hub.now() + DAY);

    // No session and no token: only a change token.
    let err = hub.auth.sign_in("bob", &otp, addr(A)).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthPasswordChangeRequired);
    let first: PasswordChangeRequired = serde_json::from_value(err.detail.unwrap()).unwrap();
    assert!(first.change_token.starts_with("osc_"));
    let request = TokenRequest {
        username: "bob".into(),
        password: otp.clone(),
        label: "laptop".into(),
        admin: false,
    };
    let err = hub
        .auth
        .exchange_password(&request, addr(A))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthPasswordChangeRequired);
    let second: PasswordChangeRequired = serde_json::from_value(err.detail.unwrap()).unwrap();

    // The change token is not an API token.
    for token in [&first.change_token, &second.change_token] {
        let err = hub.auth.authenticate_bearer(token, None).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
    }
    // Only the newest change token works, and the policy holds.
    let err = hub
        .auth
        .change_password_with_token(&first.change_token, "a new long password", None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
    let token = &second.change_token;
    for bad in ["short", otp.as_str()] {
        let err = hub
            .auth
            .change_password_with_token(token, bad, None)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::RequestInvalid, "{bad}");
    }
    let changed = hub
        .auth
        .change_password_with_token(token, "a new long password", None)
        .await
        .unwrap();
    assert!(!changed.must_change_password);
    assert_eq!(changed.otp_expires_at, None);
    // The token worked once.
    let err = hub
        .auth
        .change_password_with_token(token, "another long password", None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);

    let err = hub.auth.sign_in("bob", &otp, addr(A)).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
    hub.auth
        .sign_in("bob", "a new long password", addr(A))
        .await
        .unwrap();

    let text = hub.events.text();
    assert!(!text.contains(&otp) && !text.contains("a new long password"));
    assert!(!text.contains(&second.change_token));
    assert_eq!(hub.events.count("password.changed"), 1);
}

#[tokio::test]
async fn a_one_time_password_older_than_24_hours_is_refused() {
    let hub = hub().await;
    let created = hub.auth.init_admin("root", None).await.unwrap();

    hub.clock.advance(DAY - 1);
    let err = hub
        .auth
        .sign_in("root", &created.password, addr(A))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthPasswordChangeRequired);

    hub.clock.advance(1);
    let err = hub
        .auth
        .sign_in("root", &created.password, addr(A))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
    assert!(err.detail.is_none());
}

#[tokio::test]
async fn a_change_token_expires_after_ten_minutes() {
    let hub = hub().await;
    let created = hub.auth.init_admin("root", None).await.unwrap();
    let err = hub
        .auth
        .sign_in("root", &created.password, addr(A))
        .await
        .unwrap_err();
    let change: PasswordChangeRequired = serde_json::from_value(err.detail.unwrap()).unwrap();
    hub.clock.advance(10 * MINUTE);
    let err = hub
        .auth
        .change_password_with_token(&change.change_token, "a new long password", None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
}

#[tokio::test]
async fn the_login_exchange_gives_a_token_and_a_scope_limited_to_one_space_is_forbidden_on_another()
{
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let request = TokenRequest {
        username: "alice".into(),
        password: PASSWORD.into(),
        label: "laptop".into(),
        admin: false,
    };
    let response = hub.auth.exchange_password(&request, addr(A)).await.unwrap();
    assert!(response.token.starts_with("ost_"));
    assert_eq!(response.token.len(), 4 + 43);
    assert_eq!(response.expires_at.as_millis(), hub.now() + 30 * DAY);

    let cli = hub
        .auth
        .authenticate_bearer(&response.token, None)
        .await
        .unwrap();
    assert_eq!(cli.user.id, alice.id);
    assert_eq!(
        cli.scopes,
        Some(vec![TokenScope::Read, TokenScope::DEPLOY, TokenScope::RUN])
    );
    assert!(!cli.allows(Needed::Admin, None));

    // A publisher cannot ask for `admin`; a wrong password gets no token.
    let admin_request = TokenRequest {
        admin: true,
        ..request.clone()
    };
    let err = hub
        .auth
        .exchange_password(&admin_request, addr(A))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);
    let wrong = TokenRequest {
        password: "wrong".into(),
        ..request
    };
    let err = hub
        .auth
        .exchange_password(&wrong, addr(A))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);

    // A token limited to one space.
    let sales = "sales".parse().unwrap();
    let other = "other".parse().unwrap();
    let limited = hub
        .auth
        .create_token(
            &cli,
            NewToken {
                label: "ci".into(),
                scopes: vec![TokenScope::Deploy {
                    space: Some("sales".parse().unwrap()),
                }],
                expires_at: None,
                user: None,
            },
        )
        .await
        .unwrap();
    let ci = hub
        .auth
        .authenticate_bearer(&limited.value, None)
        .await
        .unwrap();
    ci.require(Needed::Deploy, Some(&sales)).unwrap();
    ci.require(Needed::Read, Some(&sales)).unwrap();
    for needed in [Needed::Deploy, Needed::Read] {
        let err = ci.require(needed, Some(&other)).unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthForbidden);
    }
    assert_eq!(
        ci.require(Needed::Admin, None).unwrap_err().code,
        ErrorCode::AuthForbidden
    );

    let text = hub.events.text();
    assert!(!text.contains(&response.token) && !text.contains(&limited.value));
    assert!(!text.contains(&limited.token.hash));
    assert_eq!(hub.events.count("token.created"), 2);
}

#[tokio::test]
async fn changing_a_password_ends_the_users_other_sessions() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    hub.user("bob", ServerRole::Publisher).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let here = hub.sign_in("alice").await;
    let elsewhere = hub.sign_in("alice").await;
    let bobs = hub.sign_in("bob").await;
    let content = hub.content_session(&elsewhere, &space).await;
    let decider = hub.auth.decider();
    assert!(decider.session(&content).await.is_some());

    // A wrong current password changes nothing.
    let err = hub
        .auth
        .change_password(alice.id, "wrong", "a new long password", None, addr(A))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
    hub.auth
        .authenticate_session(&elsewhere.value, None)
        .await
        .unwrap();

    hub.auth
        .change_password(
            alice.id,
            PASSWORD,
            "a new long password",
            Some(here.session.id),
            addr(A),
        )
        .await
        .unwrap();

    // The other session is gone: its next request goes to sign-in.
    let err = hub
        .auth
        .authenticate_session(&elsewhere.value, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
    // Its content session ended with it, at once.
    assert!(decider.session(&content).await.is_none());
    // The session the change came from stays, and so does everybody else's.
    hub.auth
        .authenticate_session(&here.value, None)
        .await
        .unwrap();
    hub.auth
        .authenticate_session(&bobs.value, None)
        .await
        .unwrap();

    let err = hub
        .auth
        .sign_in("alice", PASSWORD, addr(B))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
    hub.auth
        .sign_in("alice", "a new long password", addr(B))
        .await
        .unwrap();
}

#[tokio::test]
async fn init_admin_refuses_when_the_hub_already_has_an_administrator() {
    let hub = hub().await;
    let first = hub
        .auth
        .init_admin("root", Some("root@example.com"))
        .await
        .unwrap();
    assert_eq!(first.user.role, ServerRole::Admin);
    assert!(first.user.must_change_password);
    assert_eq!(first.password.len(), 20);

    let err = hub.auth.init_admin("second", None).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);
    assert!(err.message.contains("root"), "{}", err.message);
    assert!(hub.store.user_by_name("second").await.unwrap().is_none());
    assert!(!hub.events.text().contains(&first.password));
}

#[tokio::test]
async fn a_session_ends_after_12_hours_idle_and_after_7_days_at_most() {
    let hub = hub().await;
    hub.user("alice", ServerRole::Publisher).await;

    let idle = hub.sign_in("alice").await;
    hub.clock.advance(SESSION_IDLE - 1);
    hub.auth
        .authenticate_session(&idle.value, None)
        .await
        .unwrap();
    // That use moved the end.
    hub.clock.advance(SESSION_IDLE - 1);
    hub.auth
        .authenticate_session(&idle.value, None)
        .await
        .unwrap();
    hub.clock.advance(SESSION_IDLE);
    hub.auth
        .authenticate_session(&idle.value, None)
        .await
        .unwrap_err();

    let busy = hub.sign_in("alice").await;
    let start = hub.now();
    while hub.now() + HOUR < start + SESSION_MAX {
        hub.clock.advance(HOUR);
        hub.auth
            .authenticate_session(&busy.value, None)
            .await
            .unwrap();
    }
    hub.clock.advance(HOUR);
    let err = hub
        .auth
        .authenticate_session(&busy.value, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);

    // The sweep removes what has expired.
    hub.auth.sweep().await.unwrap();
    assert!(hub.store.session(busy.session.id).await.unwrap().is_none());
    assert!(hub.store.session(idle.session.id).await.unwrap().is_none());
}

#[tokio::test]
async fn signing_out_ends_the_session() {
    let hub = hub().await;
    hub.user("alice", ServerRole::Publisher).await;
    let signed_in = hub.sign_in("alice").await;
    hub.auth.sign_out(signed_in.session.id).await.unwrap();
    hub.auth
        .authenticate_session(&signed_in.value, None)
        .await
        .unwrap_err();
    hub.auth.sign_out(signed_in.session.id).await.unwrap();
}

// ---------------------------------------------------------------- G-5 ----

#[tokio::test]
async fn the_content_session_flow_completes_and_returns_to_the_page_asked_for() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let signed_in = hub.sign_in("alice").await;
    let decider = hub.auth.decider();

    let path = ReturnPath::new("/report?tab=2&x=a%2Fb").unwrap();
    let start = decider.begin_content_session(space.id, &path).await;
    assert_eq!(
        start.redirect.as_str(),
        format!(
            "https://hub.example.com/auth/authorize?space={}&state={}",
            space.id,
            start.state.expose()
        )
    );

    let outcome = hub
        .auth
        .authorize(Some(&signed_in.value), space.id, &start.state)
        .await
        .unwrap();
    let Authorized::Redirect(url) = outcome else {
        panic!("{outcome:?}");
    };
    // Back to the space's own host, which the Hub computed.
    let (address, query) = url.as_str().split_once('?').unwrap();
    assert_eq!(address, "https://sales.example-apps.com/.openseat/callback");
    let (code, state) = query.split_once("&state=").unwrap();
    assert_eq!(state, start.state.expose());
    let code = AuthCode::new(code.strip_prefix("code=").unwrap());

    let grant = decider
        .finish_content_session(space.id, &code, &start.state)
        .await
        .unwrap();
    assert_eq!(grant.return_path.as_str(), "/report?tab=2&x=a%2Fb");

    let viewer = decider.session(&grant.session).await.unwrap();
    assert_eq!(viewer.user_id, alice.id);
    assert_eq!(viewer.name, "alice");
    assert!(matches!(
        viewer.credential,
        Credential::ContentSession { space_id, .. } if space_id == space.id
    ));
    assert_eq!(
        decider.may_open(Visitor::Viewer(&viewer), space.id).await,
        AccessDecision::Allow
    );
    // The content session is for this space only.
    let other = hub.space("other", &alice, Visibility::Private).await;
    assert_eq!(
        decider.may_open(Visitor::Viewer(&viewer), other.id).await,
        AccessDecision::Deny
    );
    // Only hashes are stored.
    let hash = openseat_secrets::token_hash(grant.session.expose());
    assert!(
        hub.store
            .content_session_by_hash(&hash)
            .await
            .unwrap()
            .is_some()
    );
    let code_hash = openseat_secrets::token_hash(code.expose());
    let stored = hub
        .store
        .auth_code_by_hash(&code_hash)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.expires_at - stored.created_at, 60 * SECOND);
}

#[tokio::test]
async fn in_same_origin_mode_the_flow_returns_under_the_space_s_path_on_the_hub_host() {
    let mut config = config();
    config.space_origins = crate::SpaceOrigins {
        scheme: "http".into(),
        domain: "hub.example.com".into(),
        port: Some(8080),
        same_origin: true,
    };
    let hub = hub_with(config).await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let other = hub.space("other", &alice, Visibility::Private).await;
    let signed_in = hub.sign_in("alice").await;
    let decider = hub.auth.decider();

    let path = ReturnPath::new("/s/sales/report?tab=2").unwrap();
    let start = decider.begin_content_session(space.id, &path).await;
    let outcome = hub
        .auth
        .authorize(Some(&signed_in.value), space.id, &start.state)
        .await
        .unwrap();
    let Authorized::Redirect(url) = outcome else {
        panic!("{outcome:?}");
    };
    let (address, query) = url.as_str().split_once('?').unwrap();
    assert_eq!(
        address,
        "http://hub.example.com:8080/s/sales/.openseat/callback"
    );
    let code = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("code="))
        .unwrap();
    let code = AuthCode::new(code);

    // One host for every space does not make a code good for another.
    let stolen = decider
        .finish_content_session(other.id, &code, &start.state)
        .await
        .unwrap_err();
    assert_eq!(stolen.code, ErrorCode::AuthForbidden);
    // The attempt used the code up, as any presentation does.
    let (state, code) = hub
        .code_for(&signed_in, &space, "/s/sales/report?tab=2")
        .await;
    let grant = decider
        .finish_content_session(space.id, &code, &state)
        .await
        .unwrap();
    assert_eq!(grant.return_path.as_str(), "/s/sales/report?tab=2");
    let viewer = decider.session(&grant.session).await.unwrap();
    assert_eq!(
        decider.may_open(Visitor::Viewer(&viewer), other.id).await,
        AccessDecision::Deny
    );
}

#[tokio::test]
async fn a_callback_whose_state_does_not_match_is_refused() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let signed_in = hub.sign_in("alice").await;

    // Another flow's state, validly signed for the same space: an attacker
    // who plants a code in a victim's browser has exactly this.
    let (_, code) = hub.code_for(&signed_in, &space, "/").await;
    let foreign = hub
        .auth
        .begin_content_session(space.id, &ReturnPath::root())
        .state;
    let err = hub
        .auth
        .finish_content_session(space.id, &code, &foreign)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);

    // A state nobody signed, an altered one and an empty one.
    let (state, code) = hub.code_for(&signed_in, &space, "/").await;
    let mut altered = state.expose().to_owned();
    altered.insert(3, 'A');
    for bad in ["forged", altered.as_str(), ""] {
        let (_, code) = hub.code_for(&signed_in, &space, "/").await;
        let err = hub
            .auth
            .finish_content_session(space.id, &code, &StateValue::new(bad))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthForbidden, "{bad}");
    }
    // The code of the refused attempt is used up, even with its own state.
    let (state2, code2) = hub.code_for(&signed_in, &space, "/").await;
    hub.auth
        .finish_content_session(space.id, &code2, &foreign)
        .await
        .unwrap_err();
    hub.auth
        .finish_content_session(space.id, &code2, &state2)
        .await
        .unwrap_err();
    // An untouched flow still completes.
    hub.auth
        .finish_content_session(space.id, &code, &state)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_code_works_exactly_once() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let signed_in = hub.sign_in("alice").await;
    let (state, code) = hub.code_for(&signed_in, &space, "/").await;

    hub.auth
        .finish_content_session(space.id, &code, &state)
        .await
        .unwrap();
    let err = hub
        .auth
        .finish_content_session(space.id, &code, &state)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);

    // Of many callbacks at once, one gets the session.
    let (state, code) = hub.code_for(&signed_in, &space, "/").await;
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let (auth, state, code) = (hub.auth.clone(), state.clone(), code.clone());
        tasks.push(tokio::spawn(async move {
            auth.finish_content_session(space.id, &code, &state)
                .await
                .is_ok()
        }));
    }
    let mut granted = 0;
    for task in tasks {
        granted += usize::from(task.await.unwrap());
    }
    assert_eq!(granted, 1);

    for unknown in ["", "nope", &"A".repeat(43)] {
        let err = hub
            .auth
            .finish_content_session(space.id, &AuthCode::new(unknown), &state)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthForbidden);
    }
}

#[tokio::test]
async fn a_code_for_another_space_is_refused() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let sales = hub.space("sales", &alice, Visibility::Private).await;
    let other = hub.space("other", &alice, Visibility::Private).await;
    let signed_in = hub.sign_in("alice").await;

    // The code of `sales` presented at `other`, with either state.
    let (sales_state, code) = hub.code_for(&signed_in, &sales, "/").await;
    let err = hub
        .auth
        .finish_content_session(other.id, &code, &sales_state)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);

    let (_, code) = hub.code_for(&signed_in, &sales, "/").await;
    let other_state = hub
        .auth
        .begin_content_session(other.id, &ReturnPath::root())
        .state;
    let err = hub
        .auth
        .finish_content_session(other.id, &code, &other_state)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);

    // The Hub host does not issue a code for a state of another space.
    let err = hub
        .auth
        .authorize(Some(&signed_in.value), other.id, &sales_state)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RequestInvalid);
}

#[tokio::test]
async fn an_expired_code_is_refused() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let signed_in = hub.sign_in("alice").await;

    let (state, code) = hub.code_for(&signed_in, &space, "/").await;
    hub.clock.advance(CODE_LIFE);
    let err = hub
        .auth
        .finish_content_session(space.id, &code, &state)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);

    // One millisecond earlier it is still good.
    let (state, code) = hub.code_for(&signed_in, &space, "/").await;
    hub.clock.advance(CODE_LIFE - 1);
    hub.auth
        .finish_content_session(space.id, &code, &state)
        .await
        .unwrap();

    // A state older than its cookie's ten minutes starts nothing.
    let old = hub
        .auth
        .begin_content_session(space.id, &ReturnPath::root());
    hub.clock.advance(10 * MINUTE);
    let err = hub
        .auth
        .authorize(Some(&signed_in.value), space.id, &old.state)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RequestInvalid);
}

#[tokio::test]
async fn a_code_dies_with_the_sign_in_session_that_asked_for_it() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let signed_in = hub.sign_in("alice").await;
    let (state, code) = hub.code_for(&signed_in, &space, "/").await;
    hub.auth.sign_out(signed_in.session.id).await.unwrap();
    let err = hub
        .auth
        .finish_content_session(space.id, &code, &state)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);
}

#[tokio::test]
async fn a_return_path_that_could_leave_the_space_is_refused() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let signed_in = hub.sign_in("alice").await;

    let hostile = [
        "//evil.example.com/",
        "/\\evil.example.com",
        "https://evil.example.com/",
        "evil.example.com",
        "/a\r\nLocation: https://evil.example.com/",
        "/a\\..\\b",
        "",
    ];
    for path in hostile {
        // The proxy cannot even ask for it.
        assert!(ReturnPath::new(path).is_none(), "{path:?}");
        // And a state that carries it, signed with the Hub's own key as if
        // a fault had let it through, is still refused at both steps.
        let payload = format!(
            "openseat.state.v1\nnonce\n{}\n{}\n{path}",
            space.id,
            hub.now()
        );
        let state = StateValue::new(hub.signer.sign(SignPurpose::State, payload.as_bytes()));
        let err = hub
            .auth
            .authorize(Some(&signed_in.value), space.id, &state)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::RequestInvalid, "{path:?}");
        let (_, code) = hub.code_for(&signed_in, &space, "/").await;
        let err = hub
            .auth
            .finish_content_session(space.id, &code, &state)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthForbidden, "{path:?}");
    }

    // A value signed for another purpose is not a state.
    let payload = format!("openseat.state.v1\nnonce\n{}\n{}\n/", space.id, hub.now());
    let identity = StateValue::new(hub.signer.sign(SignPurpose::Identity, payload.as_bytes()));
    hub.auth
        .authorize(Some(&signed_in.value), space.id, &identity)
        .await
        .unwrap_err();
    // Nor is a routing value, whatever it holds.
    for payload in [payload.as_bytes(), b"{\"node\":\"n1\"}".as_slice()] {
        let routing = StateValue::new(hub.signer.sign(SignPurpose::Routing, payload));
        hub.auth
            .authorize(Some(&signed_in.value), space.id, &routing)
            .await
            .unwrap_err();
    }

    // The Hub's own paths on the space host are not a place to return to.
    for path in ["/.openseat/callback?code=x", "/.openseat"] {
        let (state, code) = hub.code_for(&signed_in, &space, path).await;
        let grant = hub
            .auth
            .finish_content_session(space.id, &code, &state)
            .await
            .unwrap();
        assert_eq!(grant.return_path.as_str(), "/");
    }
}

#[tokio::test]
async fn the_hub_host_issues_a_code_only_to_a_signed_in_user_with_access() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    hub.user("bob", ServerRole::Viewer).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let state = hub
        .auth
        .begin_content_session(space.id, &ReturnPath::root())
        .state;

    for session in [None, Some("not-a-session"), Some("")] {
        let outcome = hub.auth.authorize(session, space.id, &state).await.unwrap();
        assert_eq!(outcome, Authorized::SignInRequired);
    }
    let bob = hub.sign_in("bob").await;
    let outcome = hub
        .auth
        .authorize(Some(&bob.value), space.id, &state)
        .await
        .unwrap();
    assert_eq!(outcome, Authorized::Denied);

    // A space that does not exist, with a state signed for it.
    let nowhere = SpaceId::new();
    let state = hub
        .auth
        .begin_content_session(nowhere, &ReturnPath::root())
        .state;
    let err = hub
        .auth
        .authorize(Some(&bob.value), nowhere, &state)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RequestNotFound);
}

#[test]
fn cookies_have_the_names_and_attributes_of_the_specification() {
    let cookies = Cookies::new(false);
    assert_eq!(
        cookies.set(CookieKind::Session, "abc", true).unwrap(),
        "__Host-openseat_session=abc; HttpOnly; Secure; SameSite=Lax; Path=/"
    );
    assert_eq!(
        cookies.set(CookieKind::Content, "abc", true).unwrap(),
        "__Host-openseat_content=abc; HttpOnly; Secure; SameSite=Lax; Path=/"
    );
    assert_eq!(
        cookies.set(CookieKind::Route, "a.b", true).unwrap(),
        "__Host-openseat_route=a.b; HttpOnly; Secure; SameSite=Lax; Path=/"
    );
    assert_eq!(
        cookies.set(CookieKind::State, "a.b", true).unwrap(),
        "__Host-openseat_state=a.b; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=600"
    );
    assert_eq!(
        cookies.clear(CookieKind::State, true).unwrap(),
        "__Host-openseat_state=; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=0"
    );
    // No cookie carries a Domain: each is for one host.
    for kind in [
        CookieKind::Session,
        CookieKind::Content,
        CookieKind::Route,
        CookieKind::State,
    ] {
        assert!(!cookies.set(kind, "v", true).unwrap().contains("Domain"));
        // Over plain HTTP the Hub sets no cookie.
        assert_eq!(cookies.set(kind, "v", false), None);
        assert_eq!(cookies.clear(kind, false), None);
        assert_eq!(cookies.read("openseat_session=v", kind, false), None);
    }
    // A value that would break out of the cookie is not set.
    for bad in ["", "a;b", "a b", "a\r\nSet-Cookie: x=y", "a,b", "ü"] {
        assert_eq!(cookies.set(CookieKind::Session, bad, true), None, "{bad:?}");
    }
}

#[test]
fn insecure_cookies_are_set_over_http_only_when_the_operator_allows_them() {
    let cookies = Cookies::new(true);
    // A browser refuses `__Host-` without `Secure`, so neither is used.
    assert_eq!(
        cookies.set(CookieKind::Session, "abc", false).unwrap(),
        "openseat_session=abc; HttpOnly; SameSite=Lax; Path=/"
    );
    // Over HTTPS nothing changes.
    assert_eq!(
        cookies.set(CookieKind::Session, "abc", true).unwrap(),
        "__Host-openseat_session=abc; HttpOnly; Secure; SameSite=Lax; Path=/"
    );
    assert_eq!(
        cookies.read("openseat_session=abc", CookieKind::Session, false),
        Some("abc")
    );
}

#[test]
fn a_cookie_is_read_by_its_exact_name_and_never_when_sent_twice() {
    let cookies = Cookies::new(false);
    let header = "theme=dark; __Host-openseat_session=abc; __Host-openseat_content=xyz";
    assert_eq!(cookies.read(header, CookieKind::Session, true), Some("abc"));
    assert_eq!(cookies.read(header, CookieKind::Content, true), Some("xyz"));
    assert_eq!(cookies.read(header, CookieKind::State, true), None);
    // A cookie an application set without the prefix is not the session.
    assert_eq!(
        cookies.read("openseat_session=abc", CookieKind::Session, true),
        None
    );
    assert_eq!(
        cookies.read(
            "__Host-openseat_session=abc; __Host-openseat_session=evil",
            CookieKind::Session,
            true
        ),
        None
    );
    assert_eq!(
        cookies.read("__Host-openseat_session=", CookieKind::Session, true),
        None
    );
}

// ------------------------------------------------------------- tokens ----

#[tokio::test]
async fn a_token_is_shown_once_stored_as_a_hash_and_revoked_at_once() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let bob = hub.user("bob", ServerRole::Publisher).await;
    let alice = hub.principal(&alice).await;
    let bob = hub.principal(&bob).await;

    let issued = hub
        .auth
        .create_token(
            &alice,
            NewToken {
                label: "ci".into(),
                scopes: vec![TokenScope::DEPLOY, TokenScope::Read, TokenScope::Read],
                expires_at: Some(hub.now() + HOUR),
                user: None,
            },
        )
        .await
        .unwrap();
    assert!(issued.value.starts_with("ost_"));
    assert_eq!(
        issued.token.hash,
        openseat_secrets::token_hash(&issued.value)
    );
    assert_eq!(issued.token.scopes, ["read", "deploy"]);
    assert!(!format!("{issued:?}").contains(&issued.value));

    let listed = hub.auth.list_tokens(&alice, None).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, issued.token.id);

    // Bob can neither list nor revoke it.
    let err = hub
        .auth
        .list_tokens(&bob, Some(alice.user.id))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);
    let err = hub
        .auth
        .revoke_token(&bob, issued.token.id)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);

    hub.auth
        .authenticate_bearer(&issued.value, None)
        .await
        .unwrap();
    let decider = hub.auth.decider();
    assert!(
        decider
            .token(&TokenValue::new(&issued.value))
            .await
            .is_some()
    );

    hub.auth
        .revoke_token(&alice, issued.token.id)
        .await
        .unwrap();
    // No waiting for the cache.
    let err = hub
        .auth
        .authenticate_bearer(&issued.value, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
    assert!(
        decider
            .token(&TokenValue::new(&issued.value))
            .await
            .is_none()
    );
    assert_eq!(hub.events.count("token.revoked"), 1);
    hub.auth
        .revoke_token(&alice, issued.token.id)
        .await
        .unwrap();
}

#[tokio::test]
async fn an_expired_token_is_refused_as_expired() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let alice = hub.principal(&alice).await;
    let new = |expires_at| NewToken {
        label: "ci".into(),
        scopes: vec![TokenScope::Read],
        expires_at,
        user: None,
    };
    let issued = hub
        .auth
        .create_token(&alice, new(Some(hub.now() + HOUR)))
        .await
        .unwrap();
    hub.clock.advance(HOUR - 1);
    hub.auth
        .authenticate_bearer(&issued.value, None)
        .await
        .unwrap();
    hub.clock.advance(1);
    let err = hub
        .auth
        .authenticate_bearer(&issued.value, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthTokenExpired);
    assert!(
        hub.auth
            .decider()
            .token(&TokenValue::new(&issued.value))
            .await
            .is_none()
    );

    let err = hub
        .auth
        .create_token(&alice, new(Some(hub.now())))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RequestInvalid);
    let default = hub.auth.create_token(&alice, new(None)).await.unwrap();
    assert_eq!(default.token.expires_at, hub.now() + 30 * DAY);
}

#[tokio::test]
async fn a_token_cannot_grant_what_it_or_its_user_lacks() {
    let hub = hub().await;
    let root = hub.user("root", ServerRole::Admin).await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let root_session = hub.principal(&root).await;
    let alice_session = hub.principal(&alice).await;
    let new = |scopes: Vec<TokenScope>, user| NewToken {
        label: "t".into(),
        scopes,
        expires_at: None,
        user,
    };
    let limited_scope = TokenScope::Deploy {
        space: Some("sales".parse().unwrap()),
    };

    // `admin` is for administrators only, whoever asks.
    for actor in [&alice_session, &root_session] {
        let err = hub
            .auth
            .create_token(actor, new(vec![TokenScope::Admin], Some(alice.id)))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthForbidden);
    }
    // Only an administrator creates tokens for others.
    let err = hub
        .auth
        .create_token(&alice_session, new(vec![TokenScope::Read], Some(root.id)))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);
    let for_alice = hub
        .auth
        .create_token(&root_session, new(vec![TokenScope::Read], Some(alice.id)))
        .await
        .unwrap();
    assert_eq!(for_alice.token.user_id, alice.id);

    // A token limited to one space cannot make a wider one.
    let limited = hub
        .auth
        .create_token(&alice_session, new(vec![limited_scope.clone()], None))
        .await
        .unwrap();
    let limited = hub
        .auth
        .authenticate_bearer(&limited.value, None)
        .await
        .unwrap();
    for wider in [TokenScope::DEPLOY, TokenScope::Read, TokenScope::Admin] {
        let err = hub
            .auth
            .create_token(&limited, new(vec![wider], None))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthForbidden);
    }
    hub.auth
        .create_token(&limited, new(vec![limited_scope], None))
        .await
        .unwrap();

    // An administrator's token without `admin` is not an administrator.
    let plain = hub
        .auth
        .create_token(&root_session, new(vec![TokenScope::Read], None))
        .await
        .unwrap();
    let plain = hub
        .auth
        .authenticate_bearer(&plain.value, None)
        .await
        .unwrap();
    let err = hub
        .auth
        .create_user(&plain, "eve", None, ServerRole::Admin)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);

    for bad in [
        new(vec![], None),
        NewToken {
            label: " ".into(),
            ..new(vec![TokenScope::Read], None)
        },
    ] {
        let err = hub
            .auth
            .create_token(&alice_session, bad)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::RequestInvalid);
    }
}

#[tokio::test]
async fn a_token_limited_to_one_space_does_not_open_another_through_the_proxy() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let sales = hub.space("sales", &alice, Visibility::Private).await;
    let other = hub.space("other", &alice, Visibility::Private).await;
    let principal = hub.principal(&alice).await;
    let issued = hub
        .auth
        .create_token(
            &principal,
            NewToken {
                label: "ci".into(),
                scopes: vec![TokenScope::Deploy {
                    space: Some(sales.name.clone()),
                }],
                expires_at: None,
                user: None,
            },
        )
        .await
        .unwrap();
    let decider = hub.auth.decider();
    let viewer = decider
        .token(&TokenValue::new(&issued.value))
        .await
        .unwrap();
    assert!(matches!(viewer.credential, Credential::Token { id } if id == issued.token.id));
    assert_eq!(
        decider.may_open(Visitor::Viewer(&viewer), sales.id).await,
        AccessDecision::Allow
    );
    assert_eq!(
        decider.may_open(Visitor::Viewer(&viewer), other.id).await,
        AccessDecision::Deny
    );
}

// ------------------------------------------- users, groups and access ----

#[tokio::test]
async fn disabling_an_account_ends_its_sessions_and_refuses_its_credentials() {
    let hub = hub().await;
    let root = hub.user("root", ServerRole::Admin).await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let admin = hub.principal(&root).await;
    let signed_in = hub.sign_in("alice").await;
    let content = hub.content_session(&signed_in, &space).await;
    let request = TokenRequest {
        username: "alice".into(),
        password: PASSWORD.into(),
        label: "laptop".into(),
        admin: false,
    };
    let token = hub
        .auth
        .exchange_password(&request, addr(A))
        .await
        .unwrap()
        .token;
    let decider = hub.auth.decider();
    assert!(decider.session(&content).await.is_some());
    hub.auth.authenticate_bearer(&token, None).await.unwrap();

    let change = UserChange {
        disabled: Some(true),
        ..UserChange::default()
    };
    // A stale revision changes nothing.
    let err = hub
        .auth
        .update_user(&admin, alice.id, alice.revision + 5, change.clone())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ConflictRevision);
    let disabled = hub
        .auth
        .update_user(&admin, alice.id, alice.revision, change)
        .await
        .unwrap();
    assert!(disabled.disabled);

    hub.auth
        .authenticate_session(&signed_in.value, None)
        .await
        .unwrap_err();
    assert!(decider.session(&content).await.is_none());
    let err = hub
        .auth
        .authenticate_bearer(&token, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
    let err = hub
        .auth
        .sign_in("alice", PASSWORD, addr(A))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
    assert_eq!(hub.events.count("user.updated"), 1);
}

#[tokio::test]
async fn the_last_administrator_cannot_be_demoted_disabled_or_deleted() {
    let hub = hub().await;
    let root = hub.user("root", ServerRole::Admin).await;
    let admin = hub.principal(&root).await;
    for change in [
        UserChange {
            role: Some(ServerRole::Publisher),
            ..UserChange::default()
        },
        UserChange {
            disabled: Some(true),
            ..UserChange::default()
        },
    ] {
        let err = hub
            .auth
            .update_user(&admin, root.id, root.revision, change)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::RequestInvalid);
    }
    let err = hub
        .auth
        .delete_user(&admin, root.id, root.revision)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RequestInvalid);

    // With a second administrator it is allowed.
    let second = hub.user("second", ServerRole::Admin).await;
    let second = hub.principal(&second).await;
    hub.auth
        .update_user(
            &second,
            root.id,
            root.revision,
            UserChange {
                role: Some(ServerRole::Viewer),
                ..UserChange::default()
            },
        )
        .await
        .unwrap();
    // And the demoted one is no administrator at its next request.
    let admin = hub.principal(&root).await;
    let err = hub
        .auth
        .create_user(&admin, "eve", None, ServerRole::Viewer)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);
}

#[tokio::test]
async fn only_administrators_manage_users_and_groups_and_names_are_checked() {
    let hub = hub().await;
    let root = hub.user("root", ServerRole::Admin).await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let admin = hub.principal(&root).await;
    let publisher = hub.principal(&alice).await;

    let err = hub
        .auth
        .create_user(&publisher, "eve", None, ServerRole::Admin)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);
    let err = hub
        .auth
        .create_group(&publisher, "team", &[])
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);
    let err = hub
        .auth
        .reset_password(&publisher, root.id)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);

    for bad in ["", "-x", "a b", "a/b", "a\nb", &"a".repeat(65)] {
        let err = hub
            .auth
            .create_user(&admin, bad, None, ServerRole::Viewer)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::RequestInvalid, "{bad:?}");
    }
    let err = hub
        .auth
        .create_user(&admin, "alice", None, ServerRole::Viewer)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ConflictNameTaken);

    // A reset gives a new one-time password and ends the sessions.
    let session = hub.sign_in("alice").await;
    let reset = hub.auth.reset_password(&admin, alice.id).await.unwrap();
    hub.auth
        .authenticate_session(&session.value, None)
        .await
        .unwrap_err();
    let err = hub
        .auth
        .sign_in("alice", PASSWORD, addr(A))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
    let err = hub
        .auth
        .sign_in("alice", &reset.password, addr(A))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthPasswordChangeRequired);

    let group = hub
        .auth
        .create_group(&admin, "team", &[alice.id])
        .await
        .unwrap();
    let group = hub
        .auth
        .update_group(
            &admin,
            group.id,
            group.revision,
            "data-team",
            &[alice.id, root.id],
        )
        .await
        .unwrap();
    assert_eq!(group.name, "data-team");
    hub.auth
        .delete_group(&admin, group.id, group.revision)
        .await
        .unwrap();
    hub.auth
        .delete_user(&admin, alice.id, reset.user.revision)
        .await
        .unwrap();
    assert!(hub.store.user(alice.id).await.unwrap().is_none());

    // An account that a space, a deployment, a change or a run still
    // refers to stays, and the refusal says what to do instead.
    let dora = hub.user("dora", ServerRole::Publisher).await;
    hub.space("kept", &dora, Visibility::Private).await;
    let err = hub
        .auth
        .delete_user(&admin, dora.id, dora.revision)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ConflictRevision);
    assert!(
        err.message.contains("`dora` cannot be deleted") && err.message.contains("--disable"),
        "{}",
        err.message
    );
    assert!(hub.store.user(dora.id).await.unwrap().is_some());

    for kind in [
        "user.password_reset",
        "group.created",
        "group.updated",
        "group.deleted",
        "user.deleted",
    ] {
        assert_eq!(hub.events.count(kind), 1, "{kind}");
    }
    assert!(!hub.events.text().contains(&reset.password));
}

#[tokio::test]
async fn a_change_of_access_applies_at_once_and_ends_the_spaces_content_sessions() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let bob = hub.user("bob", ServerRole::Viewer).await;
    let carol = hub.user("carol", ServerRole::Publisher).await;
    let team = hub.group("team", &[&bob]).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let owner = hub.principal(&alice).await;
    let decider = hub.auth.decider();

    let bob_in = hub.sign_in("bob").await;
    let state = hub
        .auth
        .begin_content_session(space.id, &ReturnPath::root())
        .state;
    let denied = hub
        .auth
        .authorize(Some(&bob_in.value), space.id, &state)
        .await
        .unwrap();
    assert_eq!(denied, Authorized::Denied);
    assert_eq!(
        decider.may_open(Visitor::Anonymous, space.id).await,
        AccessDecision::Deny
    );

    // Only an owner may change access.
    let outsider = hub.principal(&carol).await;
    let rules = [(RulePrincipal::Group(team.id), SpaceRole::Viewer)];
    let err = hub
        .auth
        .set_access(
            &outsider,
            space.id,
            space.revision,
            Visibility::Public,
            &rules,
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);

    // Grant the group: bob gets in through it, with no wait for the cache.
    let space = hub
        .auth
        .set_access(
            &owner,
            space.id,
            space.revision,
            Visibility::Private,
            &rules,
        )
        .await
        .unwrap();
    let content = hub.content_session(&bob_in, &space).await;
    let viewer = decider.session(&content).await.unwrap();
    assert_eq!(viewer.groups, ["team"]);
    assert_eq!(
        decider.may_open(Visitor::Viewer(&viewer), space.id).await,
        AccessDecision::Allow
    );

    // Take it away: the content session ends and the viewer is denied.
    let space = hub
        .auth
        .set_access(&owner, space.id, space.revision, Visibility::Private, &[])
        .await
        .unwrap();
    assert!(decider.session(&content).await.is_none());
    assert_eq!(
        decider.may_open(Visitor::Viewer(&viewer), space.id).await,
        AccessDecision::Deny
    );

    // Public: anybody.
    let public = hub
        .auth
        .set_access(&owner, space.id, space.revision, Visibility::Public, &[])
        .await
        .unwrap();
    assert_eq!(
        decider.may_open(Visitor::Anonymous, space.id).await,
        AccessDecision::Allow
    );

    // A stale revision, a rule named twice and an unknown principal.
    let twice = [
        (RulePrincipal::User(bob.id), SpaceRole::Viewer),
        (RulePrincipal::User(bob.id), SpaceRole::Owner),
    ];
    let ghost = [(
        RulePrincipal::User(openseat_types::id::UserId::new()),
        SpaceRole::Viewer,
    )];
    let err = hub
        .auth
        .set_access(&owner, space.id, space.revision, Visibility::Private, &[])
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ConflictRevision);
    for bad in [&twice[..], &ghost[..]] {
        let err = hub
            .auth
            .set_access(&owner, space.id, public.revision, Visibility::Private, bad)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::RequestInvalid);
    }
    assert_eq!(
        hub.store.space(space.id).await.unwrap().unwrap().visibility,
        Visibility::Public
    );
    assert_eq!(hub.events.count("access.changed"), 3);
}

// -------------------------------------------------------------- cache ----

const TTL: i64 = 30 * SECOND;
const MAX_STALE: i64 = 5 * MINUTE;

fn flaky_cache(hub: &Hub, capacity: usize) -> (AccessCache<Flaky>, Flaky) {
    let source = Flaky::new(&hub.store);
    let handle = Flaky {
        inner: source.inner.clone(),
        down: Arc::clone(&source.down),
        reads: Arc::clone(&source.reads),
        token_touches: Arc::clone(&source.token_touches),
    };
    let cache = AccessCache::new(
        source,
        hub.clock.clone(),
        Duration::from_secs(30),
        Duration::from_secs(300),
        capacity,
    );
    (cache, handle)
}

#[tokio::test]
async fn a_fresh_entry_is_served_without_the_database_and_read_again_after_the_ttl() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let signed_in = hub.sign_in("alice").await;
    let content = hub.content_session(&signed_in, &space).await;
    let (cache, source) = flaky_cache(&hub, 100);

    let viewer = cache.session(&content).await.unwrap();
    assert_eq!(
        cache.may_open(Visitor::Viewer(&viewer), space.id).await,
        AccessDecision::Allow
    );
    let after_first = source.reads.load(Ordering::SeqCst);
    assert!(after_first > 0);

    hub.clock.advance(TTL - 1);
    for _ in 0..20 {
        cache.session(&content).await.unwrap();
        cache.may_open(Visitor::Viewer(&viewer), space.id).await;
    }
    assert_eq!(source.reads.load(Ordering::SeqCst), after_first);

    hub.clock.advance(1);
    cache.session(&content).await.unwrap();
    assert!(source.reads.load(Ordering::SeqCst) > after_first);
}

#[tokio::test]
async fn a_revocation_made_elsewhere_applies_within_the_ttl_and_at_once_after_invalidation() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let bob = hub.user("bob", ServerRole::Viewer).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    hub.grant(&space, RulePrincipal::User(bob.id), SpaceRole::Viewer)
        .await;
    let signed_in = hub.sign_in("bob").await;
    let content = hub.content_session(&signed_in, &space).await;
    let (cache, _) = flaky_cache(&hub, 100);
    let viewer = cache.session(&content).await.unwrap();
    let open = async || cache.may_open(Visitor::Viewer(&viewer), space.id).await;
    assert_eq!(open().await, AccessDecision::Allow);

    // The rule is removed behind the cache's back, as another node would.
    use openseat_store::repo::AccessRepo;
    hub.store
        .delete_access_rule(space.id, RulePrincipal::User(bob.id))
        .await
        .unwrap();
    hub.clock.advance(TTL - 1);
    assert_eq!(open().await, AccessDecision::Allow);
    hub.clock.advance(1);
    assert_eq!(open().await, AccessDecision::Deny);

    // Granted again elsewhere; this node's API invalidates and sees it now.
    hub.grant(&space, RulePrincipal::User(bob.id), SpaceRole::Viewer)
        .await;
    assert_eq!(open().await, AccessDecision::Deny);
    cache.invalidate(space.id);
    assert_eq!(open().await, AccessDecision::Allow);

    // A sign-in session deleted elsewhere takes its content session along.
    assert!(cache.session(&content).await.is_some());
    hub.store
        .delete_session(signed_in.session.id)
        .await
        .unwrap();
    assert!(cache.session(&content).await.is_some());
    cache.invalidate_user(bob.id);
    assert!(cache.session(&content).await.is_none());
}

#[tokio::test]
async fn without_the_database_entries_serve_until_max_stale_and_then_nothing_is_vouched_for() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let private = hub.space("sales", &alice, Visibility::Private).await;
    let public = hub.space("docs", &alice, Visibility::Public).await;
    let unseen = hub.space("unseen", &alice, Visibility::Public).await;
    let signed_in = hub.sign_in("alice").await;
    let content = hub.content_session(&signed_in, &private).await;
    let uncached = hub.content_session(&signed_in, &private).await;
    let principal = hub.principal(&alice).await;
    let token = hub
        .auth
        .create_token(
            &principal,
            NewToken {
                label: "ci".into(),
                scopes: vec![TokenScope::Read],
                expires_at: None,
                user: None,
            },
        )
        .await
        .unwrap();
    let (cache, source) = flaky_cache(&hub, 100);

    let viewer = cache.session(&content).await.unwrap();
    let open = async |space| cache.may_open(Visitor::Viewer(&viewer), space).await;
    assert_eq!(open(private.id).await, AccessDecision::Allow);
    assert_eq!(
        cache.may_open(Visitor::Anonymous, public.id).await,
        AccessDecision::Allow
    );
    assert!(matches!(
        cache.token_lookup(&token.value).await,
        TokenLookup::Found(_)
    ));

    source.down.store(true, Ordering::SeqCst);

    // Within the time-to-live nothing is even asked.
    hub.clock.advance(TTL - 1);
    assert_eq!(open(private.id).await, AccessDecision::Allow);
    // Past it, the stale entries serve up to the limit.
    hub.clock.advance(MAX_STALE - TTL + 1);
    assert!(cache.session(&content).await.is_some());
    assert_eq!(open(private.id).await, AccessDecision::Allow);
    assert!(matches!(
        cache.token_lookup(&token.value).await,
        TokenLookup::Found(_)
    ));
    // What was never cached cannot be vouched for.
    assert!(cache.session(&uncached).await.is_none());
    assert_eq!(open(unseen.id).await, AccessDecision::Unavailable);
    // A visitor without a session is not sent to a sign-in that cannot work.
    assert_eq!(
        cache.may_open(Visitor::Anonymous, private.id).await,
        AccessDecision::Unavailable
    );

    // One millisecond past the limit.
    hub.clock.advance(1);
    assert!(cache.session(&content).await.is_none());
    assert_eq!(open(private.id).await, AccessDecision::Unavailable);
    assert_eq!(
        cache.token_lookup(&token.value).await,
        TokenLookup::Unavailable
    );
    assert!(cache.token(&TokenValue::new(&token.value)).await.is_none());
    // Public spaces keep serving, for anybody.
    hub.clock.advance(HOUR);
    assert_eq!(
        cache.may_open(Visitor::Anonymous, public.id).await,
        AccessDecision::Allow
    );
    assert_eq!(open(public.id).await, AccessDecision::Allow);

    // The database returns: everything works again at the next request.
    source.down.store(false, Ordering::SeqCst);
    let viewer = cache.session(&content).await.unwrap();
    assert_eq!(
        cache.may_open(Visitor::Viewer(&viewer), private.id).await,
        AccessDecision::Allow
    );
    assert_eq!(
        cache.may_open(Visitor::Anonymous, private.id).await,
        AccessDecision::Deny
    );
    assert!(cache.session(&uncached).await.is_some());
    assert!(matches!(
        cache.token_lookup(&token.value).await,
        TokenLookup::Found(_)
    ));
}

#[tokio::test]
async fn the_facade_reports_an_unreachable_database_for_an_unknown_token() {
    let hub = hub().await;
    hub.store.close().await;
    let err = hub
        .auth
        .authenticate_bearer(&format!("ost_{}", "a".repeat(43)), None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::StorageDatabaseUnavailable);
    let err = hub
        .auth
        .sign_in("alice", PASSWORD, addr(A))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::StorageDatabaseUnavailable);
}

#[tokio::test]
async fn the_use_of_a_token_is_written_at_most_once_a_minute() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let principal = hub.principal(&alice).await;
    let token = hub
        .auth
        .create_token(
            &principal,
            NewToken {
                label: "ci".into(),
                scopes: vec![TokenScope::Read],
                expires_at: None,
                user: None,
            },
        )
        .await
        .unwrap();
    let (cache, source) = flaky_cache(&hub, 100);
    let started = hub.now();

    for _ in 0..50 {
        cache.token_lookup(&token.value).await;
        hub.clock.advance(SECOND);
    }
    assert_eq!(source.token_touches.load(Ordering::SeqCst), 1);
    let stored = hub.store.token(token.token.id).await.unwrap().unwrap();
    assert_eq!(stored.last_used_at, Some(started));

    hub.clock.advance(10 * SECOND);
    cache.token_lookup(&token.value).await;
    assert_eq!(source.token_touches.load(Ordering::SeqCst), 2);
    let stored = hub.store.token(token.token.id).await.unwrap().unwrap();
    assert_eq!(stored.last_used_at, Some(started + MINUTE));

    // A cache that starts empty reads the time from the row: no new write.
    let (fresh, fresh_source) = flaky_cache(&hub, 100);
    fresh.token_lookup(&token.value).await;
    assert_eq!(fresh_source.token_touches.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_cache_never_holds_more_than_its_capacity() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let (cache, source) = flaky_cache(&hub, 3);
    let mut spaces = Vec::new();
    for n in 0..8 {
        let space = hub
            .space(&format!("space-{n}"), &alice, Visibility::Public)
            .await;
        hub.clock.advance(1);
        assert_eq!(
            cache.may_open(Visitor::Anonymous, space.id).await,
            AccessDecision::Allow
        );
        spaces.push(space);
    }
    assert_eq!(cache.sizes().spaces, 3);

    // The newest stayed; the oldest made room and is read again when asked.
    let before = source.reads.load(Ordering::SeqCst);
    cache.may_open(Visitor::Anonymous, spaces[7].id).await;
    assert_eq!(source.reads.load(Ordering::SeqCst), before);
    cache.may_open(Visitor::Anonymous, spaces[0].id).await;
    assert!(source.reads.load(Ordering::SeqCst) > before);
    assert_eq!(cache.sizes().spaces, 3);

    // Guessing session and token values does not fill the cache.
    for n in 0..20 {
        let guess = format!("{n:043}");
        assert!(
            cache
                .session(&ContentSessionValue::new(&guess))
                .await
                .is_none()
        );
        assert_eq!(
            cache.token_lookup(&format!("ost_{guess}")).await,
            TokenLookup::Unknown
        );
    }
    assert_eq!(cache.sizes().sessions, 0);
    assert_eq!(cache.sizes().tokens, 0);
}

#[tokio::test]
async fn using_a_space_keeps_the_sign_in_session_alive_and_its_end_ends_the_content_session() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let signed_in = hub.sign_in("alice").await;
    let content = hub.content_session(&signed_in, &space).await;
    let (cache, _) = flaky_cache(&hub, 100);

    // Used every hour for a day: far past twelve idle hours on the Hub host.
    for _ in 0..24 {
        hub.clock.advance(HOUR);
        assert!(cache.session(&content).await.is_some());
    }
    hub.auth
        .authenticate_session(&signed_in.value, None)
        .await
        .unwrap();

    // Left alone for twelve hours, both are over.
    hub.clock.advance(SESSION_IDLE);
    assert!(cache.session(&content).await.is_none());
    hub.auth
        .authenticate_session(&signed_in.value, None)
        .await
        .unwrap_err();

    // And nothing outlives seven days, however busy.
    let signed_in = hub.sign_in("alice").await;
    let content = hub.content_session(&signed_in, &space).await;
    let start = hub.now();
    while hub.now() + HOUR < start + SESSION_MAX {
        hub.clock.advance(HOUR);
        assert!(cache.session(&content).await.is_some());
    }
    hub.clock.advance(HOUR);
    assert!(cache.session(&content).await.is_none());
}

#[tokio::test]
async fn the_lists_of_visible_spaces_follow_the_same_rules() {
    use crate::access::{Who, visible_spaces};
    use openseat_store::repo::AccessRepo;
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let bob = hub.user("bob", ServerRole::Viewer).await;
    let secret = hub.space("secret", &alice, Visibility::Private).await;
    let shared = hub.space("shared", &alice, Visibility::Private).await;
    hub.space("internal", &alice, Visibility::AllUsers).await;
    hub.space("docs", &alice, Visibility::Public).await;
    hub.grant(&shared, RulePrincipal::User(bob.id), SpaceRole::Viewer)
        .await;

    let spaces = hub.store.list_spaces().await.unwrap();
    let mut rules = Vec::new();
    for space in &spaces {
        rules.push(hub.store.list_access_rules(space.id).await.unwrap());
    }
    let pairs = || spaces.iter().zip(rules.iter().map(Vec::as_slice));
    let names = |who: Who<'_>| -> Vec<String> {
        visible_spaces(who, pairs())
            .iter()
            .map(|s| s.name.to_string())
            .collect()
    };
    let bob = hub.principal(&bob).await.subject();
    let alice = hub.principal(&alice).await.subject();
    assert_eq!(names(Who::Anonymous), ["docs"]);
    assert_eq!(names(Who::User(&bob)), ["docs", "internal", "shared"]);
    assert_eq!(
        names(Who::User(&alice)),
        ["docs", "internal", "secret", "shared"]
    );
    assert_eq!(secret.owner_id, alice.user_id);
}

#[tokio::test]
async fn the_local_provider_names_the_account_and_other_identities_are_found_by_their_link() {
    use crate::provider::{
        Credential as Presented, ExternalIdentity, LocalProvider, Provider, find_account,
        link_identity,
    };
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    hub.group("team", &[&alice]).await;
    let provider = LocalProvider::new(hub.auth.clone());
    assert_eq!(provider.name(), "local");

    let password = Presented::Password {
        username: "alice",
        password: PASSWORD,
    };
    assert!(!format!("{password:?}").contains(PASSWORD));
    let identity = provider.authenticate(password, addr(A)).await.unwrap();
    assert_eq!(identity.subject, "alice");
    assert_eq!(identity.groups, Some(vec!["team".to_owned()]));
    let found = find_account(&hub.store, &identity).await.unwrap().unwrap();
    assert_eq!(found.id, alice.id);

    let wrong = Presented::Password {
        username: "alice",
        password: "wrong",
    };
    let err = provider.authenticate(wrong, addr(A)).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
    let callback = Presented::Callback { query: "code=x" };
    let err = provider.authenticate(callback, addr(A)).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::RequestInvalid);

    // An identity of another provider is nobody until it is linked, even
    // when its subject is an account's name.
    let external = ExternalIdentity {
        provider: "oidc".into(),
        subject: "alice".into(),
        display_name: None,
        email: None,
        username: None,
        groups: None,
        auth_time: None,
    };
    assert!(find_account(&hub.store, &external).await.unwrap().is_none());
    link_identity(&hub.store, alice.id, &external, hub.now())
        .await
        .unwrap();
    let found = find_account(&hub.store, &external).await.unwrap().unwrap();
    assert_eq!(found.id, alice.id);
}

// ------------------------------------------- sign-ins at the same moment ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn of_many_wrong_guesses_made_at_once_only_the_free_ones_are_checked() {
    let hub = hub().await;
    hub.user("alice", ServerRole::Publisher).await;

    let mut guesses = Vec::new();
    for n in 0..40 {
        let auth = hub.auth.clone();
        guesses.push(tokio::spawn(async move {
            auth.sign_in("alice", &format!("wrong guess {n}"), addr(A))
                .await
                .map(|_| ())
        }));
    }
    let (mut refused, mut throttled) = (0, 0);
    for guess in guesses {
        match guess.await.unwrap().unwrap_err().code {
            ErrorCode::AuthInvalidCredentials => refused += 1,
            ErrorCode::AuthThrottled => throttled += 1,
            // In particular never a conflict of the storage.
            other => panic!("a guess was answered with {other:?}"),
        }
    }
    assert_eq!(
        (refused, throttled),
        (5, 35),
        "only the free attempts are checked"
    );
    assert_eq!(hub.events.count("sign_in.failed"), 5);

    // The right password, tried while the delay runs, does not sign in:
    // neither alone nor among others at the same moment.
    let mut tries = Vec::new();
    for _ in 0..8 {
        let auth = hub.auth.clone();
        tries.push(tokio::spawn(async move {
            auth.sign_in("alice", PASSWORD, addr(A)).await.map(|_| ())
        }));
    }
    for attempt in tries {
        let err = attempt.await.unwrap().unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthThrottled);
    }
    assert_eq!(hub.events.count("sign_in.succeeded"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn guesses_made_at_once_are_bounded_on_the_token_exchange_and_the_password_change_too() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;

    let mut guesses = Vec::new();
    for n in 0..20 {
        let auth = hub.auth.clone();
        guesses.push(tokio::spawn(async move {
            let request = TokenRequest {
                username: "alice".to_owned(),
                password: format!("wrong guess {n}"),
                label: String::new(),
                admin: false,
            };
            auth.exchange_password(&request, addr(A)).await.map(|_| ())
        }));
    }
    for n in 0..20 {
        let auth = hub.auth.clone();
        guesses.push(tokio::spawn(async move {
            auth.change_password(
                alice.id,
                &format!("wrong guess {n}"),
                "a new long password",
                None,
                addr(A),
            )
            .await
            .map(|_| ())
        }));
    }
    let (mut refused, mut throttled) = (0, 0);
    for guess in guesses {
        match guess.await.unwrap().unwrap_err().code {
            ErrorCode::AuthInvalidCredentials => refused += 1,
            ErrorCode::AuthThrottled => throttled += 1,
            other => panic!("a guess was answered with {other:?}"),
        }
    }
    // The two ways share one count for the name and address.
    assert_eq!((refused, throttled), (5, 35));
}

#[tokio::test]
async fn a_sign_in_that_cannot_get_a_turn_to_hash_is_turned_away_as_throttled() {
    let mut config = config();
    config.hash_parallelism = 1;
    config.hash_wait = Duration::from_millis(30);
    let hub = hub_with(config).await;
    hub.user("alice", ServerRole::Publisher).await;

    // Another request is hashing: the only turn is taken.
    let turn = hub.auth.inner.hash_slots.clone().acquire_owned().await;
    let err = hub
        .auth
        .sign_in("alice", PASSWORD, addr(A))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthThrottled);
    assert!(err.message.contains("try again"), "{}", err.message);

    drop(turn);
    hub.auth.sign_in("alice", PASSWORD, addr(A)).await.unwrap();
}

#[test]
fn only_a_few_passwords_are_hashed_at_once_by_default() {
    let config = crate::AuthConfig::new("https://hub.example.com", config().space_origins);
    assert!((1..=4).contains(&config.hash_parallelism));
}

// ------------------------------------- passwords and the tokens under them ----

async fn login_token(hub: &Hub, name: &str, password: &str) -> String {
    let request = TokenRequest {
        username: name.to_owned(),
        password: password.to_owned(),
        label: "laptop".to_owned(),
        admin: false,
    };
    hub.auth
        .exchange_password(&request, addr(B))
        .await
        .unwrap()
        .token
}

#[tokio::test]
async fn a_password_reset_by_an_administrator_revokes_the_users_tokens() {
    let hub = hub().await;
    let root = hub.user("root", ServerRole::Admin).await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let root = hub.principal(&root).await;
    let token = login_token(&hub, "alice", PASSWORD).await;
    let roots = login_token(&hub, "root", PASSWORD).await;
    // Used once, so that the cache holds it.
    hub.auth.authenticate_bearer(&token, None).await.unwrap();

    hub.auth.reset_password(&root, alice.id).await.unwrap();

    let err = hub
        .auth
        .authenticate_bearer(&token, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
    assert!(
        hub.store
            .list_tokens(Some(alice.id))
            .await
            .unwrap()
            .is_empty()
    );
    // Nobody else's token is touched.
    hub.auth.authenticate_bearer(&roots, None).await.unwrap();
}

#[tokio::test]
async fn a_token_of_an_account_that_must_change_its_password_is_refused_and_dies_with_the_change() {
    let hub = hub().await;
    let root = hub.user("root", ServerRole::Admin).await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let root = hub.principal(&root).await;
    let reset = hub.auth.reset_password(&root, alice.id).await.unwrap();

    // A token that is stored all the same, as one written by a request
    // that raced the reset would be.
    let value = format!("ost_{}", crate::random_value().unwrap());
    let stale = openseat_store::model::Token {
        id: openseat_types::id::TokenId::new(),
        created_at: hub.now(),
        updated_at: hub.now(),
        revision: 1,
        user_id: alice.id,
        hash: openseat_secrets::token_hash(&value),
        scopes: vec!["read".to_owned(), "deploy".to_owned()],
        expires_at: hub.now() + DAY,
        last_used_at: None,
        label: "stale".to_owned(),
    };
    hub.store.insert_token(&stale).await.unwrap();
    let err = hub
        .auth
        .authenticate_bearer(&value, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
    assert!(
        hub.auth
            .decider()
            .token(&TokenValue::new(value.clone()))
            .await
            .is_none()
    );

    // Choosing the new password with the change token revokes it for good.
    let err = hub
        .auth
        .sign_in("alice", &reset.password, addr(A))
        .await
        .unwrap_err();
    let change: PasswordChangeRequired = serde_json::from_value(err.detail.unwrap()).unwrap();
    hub.auth
        .change_password_with_token(&change.change_token, "a new long password", None)
        .await
        .unwrap();
    assert!(
        hub.store
            .list_tokens(Some(alice.id))
            .await
            .unwrap()
            .is_empty()
    );
    let err = hub
        .auth
        .authenticate_bearer(&value, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
}

#[tokio::test]
async fn changing_ones_own_password_revokes_all_ones_tokens_and_nobody_elses() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    hub.user("bob", ServerRole::Publisher).await;
    let here = hub.sign_in("alice").await;
    let first = login_token(&hub, "alice", PASSWORD).await;
    let second = login_token(&hub, "alice", PASSWORD).await;
    let bobs = login_token(&hub, "bob", PASSWORD).await;
    for token in [&first, &second, &bobs] {
        hub.auth.authenticate_bearer(token, None).await.unwrap();
    }

    hub.auth
        .change_password(
            alice.id,
            PASSWORD,
            "a new long password",
            Some(here.session.id),
            addr(A),
        )
        .await
        .unwrap();

    for token in [&first, &second] {
        let err = hub.auth.authenticate_bearer(token, None).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
    }
    hub.auth.authenticate_bearer(&bobs, None).await.unwrap();
    // The session the change came from stays.
    hub.auth
        .authenticate_session(&here.value, None)
        .await
        .unwrap();
    // A new token comes from signing in with the new password.
    let fresh = login_token(&hub, "alice", "a new long password").await;
    hub.auth.authenticate_bearer(&fresh, None).await.unwrap();
}

// ----- stage 2a: the limits on sessions and local passwords -----

#[tokio::test]
async fn a_session_ends_at_the_configured_longest_life_however_much_it_is_used() {
    let mut config = config();
    config.session_max = Duration::from_secs(60 * 60);
    let hub = hub_with(config).await;
    hub.user("alice", ServerRole::Publisher).await;
    let session = hub.sign_in("alice").await;
    // Used every ten minutes.
    for _ in 0..5 {
        hub.clock.advance(10 * MINUTE);
        hub.auth
            .authenticate_session(&session.value, None)
            .await
            .unwrap();
    }
    hub.clock.advance(10 * MINUTE - 1);
    hub.auth
        .authenticate_session(&session.value, None)
        .await
        .unwrap();
    hub.clock.advance(1);
    let err = hub
        .auth
        .authenticate_session(&session.value, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
}

#[tokio::test]
async fn with_local_passwords_for_administrators_only_a_right_password_is_refused_like_a_wrong_one()
{
    let mut config = config();
    config.local = openseat_types::config::LocalSignIn::AdminOnly;
    let hub = hub_with(config).await;
    hub.user("alice", ServerRole::Publisher).await;
    hub.user("root", ServerRole::Admin).await;

    let right = hub
        .auth
        .sign_in("alice", PASSWORD, addr(A))
        .await
        .unwrap_err();
    let wrong = hub
        .auth
        .sign_in("alice", "not the password!", addr(A))
        .await
        .unwrap_err();
    let nobody = hub
        .auth
        .sign_in("nobody", PASSWORD, addr(A))
        .await
        .unwrap_err();
    assert_eq!(right.code, ErrorCode::AuthInvalidCredentials);
    // Nothing tells the three apart.
    assert_eq!(right.message, wrong.message);
    assert_eq!(right.message, nobody.message);
    // The same on the way of the CLI.
    let request = TokenRequest {
        username: "alice".into(),
        password: PASSWORD.into(),
        label: "x".into(),
        admin: false,
    };
    let err = hub
        .auth
        .exchange_password(&request, addr(A))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);

    hub.auth.sign_in("root", PASSWORD, addr(B)).await.unwrap();
}

// ----- stage 2a: limits found in review -----

#[tokio::test]
async fn device_starts_are_limited_per_network_of_an_ipv6_address() {
    use crate::device::{START_WINDOW, STARTS_PER_WINDOW};
    use openseat_types::api::device::DeviceRequest;
    let hub = hub().await;
    let request = DeviceRequest {
        label: "laptop".into(),
        scopes: None,
    };
    // Every start from another address of one /64 network.
    for n in 0..STARTS_PER_WINDOW {
        hub.auth
            .device_start(&request, addr(&format!("2001:db8:1:2::{n:x}")))
            .await
            .unwrap();
    }
    let err = hub
        .auth
        .device_start(&request, addr("2001:db8:1:2:ffff::1"))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthThrottled);
    // Another network, and an IPv4 address, are other clients.
    hub.auth
        .device_start(&request, addr("2001:db8:1:3::1"))
        .await
        .unwrap();
    hub.auth.device_start(&request, addr(A)).await.unwrap();
    // After the window the network may start again.
    hub.clock.advance(START_WINDOW + 1);
    hub.auth
        .device_start(&request, addr("2001:db8:1:2::1"))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_label_with_invisible_characters_is_stored_without_them() {
    use openseat_store::repo::ProviderRepo;
    use openseat_types::api::device::{DeviceRequest, normalize_user_code};
    let hub = hub().await;
    let request = DeviceRequest {
        label: "ci\u{202E}nimda\u{200B}  server\n".into(),
        scopes: None,
    };
    let started = hub.auth.device_start(&request, addr(A)).await.unwrap();
    let code = normalize_user_code(&started.user_code).unwrap();
    let row = hub
        .store
        .device_code_by_user_code(&openseat_secrets::token_hash(&code))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.label, "cinimda server");
    // A token's label that its owner chooses is refused with them.
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let principal = hub.principal(&alice).await;
    let err = hub
        .auth
        .create_token(
            &principal,
            NewToken {
                label: "ci\u{202E}".into(),
                scopes: vec![TokenScope::Read],
                expires_at: None,
                user: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RequestInvalid);
}

#[tokio::test]
async fn only_a_session_or_a_token_that_reads_or_deploys_everywhere_manages_tokens() {
    // The API asks this before it lists, creates or revokes a token.
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let session = hub.principal(&alice).await;
    assert!(session.may_manage_tokens());
    let space: openseat_types::id::SpaceName = "reports".parse().unwrap();
    let with = |scopes: Vec<TokenScope>| {
        let mut principal = session.clone();
        principal.scopes = Some(scopes);
        principal
    };
    let run_one = TokenScope::Run {
        space: Some(space.clone()),
    };
    let deploy_one = TokenScope::Deploy {
        space: Some(space.clone()),
    };
    for (scopes, may) in [
        (vec![TokenScope::Read], true),
        (vec![TokenScope::DEPLOY], true),
        (vec![TokenScope::Read, TokenScope::RUN], true),
        (vec![TokenScope::RUN], false),
        (vec![run_one.clone()], false),
        (vec![TokenScope::RUN, run_one.clone()], false),
        (vec![TokenScope::RUN, deploy_one.clone()], false),
        (vec![deploy_one], false),
        (vec![], false),
    ] {
        let principal = with(scopes.clone());
        assert_eq!(principal.may_manage_tokens(), may, "{scopes:?}");
        assert_eq!(
            principal.require_token_management().is_ok(),
            may,
            "{scopes:?}"
        );
    }
    // A run token still reads.
    assert!(with(vec![TokenScope::RUN]).allows(Needed::Read, None));
}
