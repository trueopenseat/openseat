//! Behaviour over a real database: the acceptance tests G-4 and the
//! auth side of G-5, tokens, account changes, and the access cache.

use crate::admin::UserChange;
use crate::cache::{AccessCache, TokenLookup};
use crate::session::{Authorized, CODE_LIFE, CookieKind, Cookies, SESSION_IDLE, SESSION_MAX};
use crate::testing::*;
use crate::token::NewToken;
use crate::{DAY, HOUR, MINUTE, SECOND};
use openseat_store::model::{Principal as RulePrincipal, ServerRole, SpaceRole, User};
use openseat_store::repo::{
    AccessRepo, GroupRepo, MemberRepo, SessionRepo, SpaceRepo, TokenRepo, UserRepo,
};
use openseat_types::ErrorCode;
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::api::meta::Addressing;
use openseat_types::api::tokens::{Needed, ScopeEntry, TokenScope};
use openseat_types::id::{AddressId, SpaceId};
use openseat_types::permissions::Perm;
use openseat_types::ports::{
    AccessDecision, AuthCode, ContentSessionValue, Credential, Place, ReturnPath, SessionScope,
    SignPurpose, StateValue, TokenValue, Visitor,
};
use openseat_types::project::Visibility;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

const A: &str = "192.0.2.1";

/// Legacy words as the entries a new token asks for.
fn entries(words: Vec<TokenScope>) -> Vec<ScopeEntry> {
    words.into_iter().map(ScopeEntry::from).collect()
}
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
        provider: None,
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
        provider: None,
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
        Some(vec![
            TokenScope::Read.into(),
            TokenScope::DEPLOY.into(),
            TokenScope::RUN.into()
        ])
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
                scopes: entries(vec![TokenScope::Deploy {
                    space: Some("sales".parse().unwrap()),
                }]),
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

    // The login token is from a sign-in in person (B14); the one made with
    // `tokens create` is not, however new.
    assert_eq!(cli.signed_in_at, Some(hub.now()));
    cli.require_recent_sign_in(hub.now()).unwrap();
    assert_eq!(ci.signed_in_at, None);
    assert_eq!(
        ci.require_recent_sign_in(hub.now()).unwrap_err().code,
        ErrorCode::AuthRecentSigninRequired
    );
    // Fifteen minutes later the login token is still good for the rest,
    // but no longer counts as recent.
    hub.clock.advance(15 * MINUTE);
    let cli = hub
        .auth
        .authenticate_bearer(&response.token, None)
        .await
        .unwrap();
    cli.require_recent_sign_in(hub.now()).unwrap();
    hub.clock.advance(1);
    let err = cli.require_recent_sign_in(hub.now()).unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthRecentSigninRequired);
    assert!(err.message.contains("openseat login"), "{}", err.message);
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
    let start = decider
        .begin_content_session(hub.at(&space).await, &path)
        .await;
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
        .finish_content_session(hub.at(&space).await, &code, &start.state)
        .await
        .unwrap();
    assert_eq!(grant.return_path.as_str(), "/report?tab=2&x=a%2Fb");

    let viewer = decider.session(&grant.session).await.unwrap();
    assert_eq!(viewer.user_id, alice.id);
    assert_eq!(viewer.name, "alice");
    assert!(matches!(
        viewer.credential,
        Credential::ContentSession { scope: SessionScope::Address(at), .. }
            if at == hub.at(&space).await
    ));
    assert_eq!(
        decider
            .may_open(Visitor::Viewer(&viewer), hub.at(&space).await)
            .await,
        AccessDecision::Allow
    );
    // The content session is for this space only.
    let other = hub.space("other", &alice, Visibility::Private).await;
    assert_eq!(
        decider
            .may_open(Visitor::Viewer(&viewer), hub.at(&other).await)
            .await,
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
        addressing: Addressing::SameOrigin {
            hub_host: "hub.example.com".into(),
        },
        port: Some(8080),
        domain_port: Some(8080),
    };
    let hub = hub_with(config).await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let other = hub.space("other", &alice, Visibility::Private).await;
    let signed_in = hub.sign_in("alice").await;
    let decider = hub.auth.decider();

    let path = ReturnPath::new("/s/sales/report?tab=2").unwrap();
    let start = decider
        .begin_content_session(hub.at(&space).await, &path)
        .await;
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
        .finish_content_session(hub.at(&other).await, &code, &start.state)
        .await
        .unwrap_err();
    assert_eq!(stolen.code, ErrorCode::AuthForbidden);
    // The attempt used the code up, as any presentation does.
    let (state, code) = hub
        .code_for(&signed_in, &space, "/s/sales/report?tab=2")
        .await;
    let grant = decider
        .finish_content_session(hub.at(&space).await, &code, &state)
        .await
        .unwrap();
    assert_eq!(grant.return_path.as_str(), "/s/sales/report?tab=2");
    let viewer = decider.session(&grant.session).await.unwrap();
    assert_eq!(
        decider
            .may_open(Visitor::Viewer(&viewer), hub.at(&other).await)
            .await,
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
        .begin_content_session(hub.at(&space).await, &ReturnPath::root())
        .state;
    let err = hub
        .auth
        .finish_content_session(hub.at(&space).await, &code, &foreign)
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
            .finish_content_session(hub.at(&space).await, &code, &StateValue::new(bad))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthForbidden, "{bad}");
    }
    // The code of the refused attempt is used up, even with its own state.
    let (state2, code2) = hub.code_for(&signed_in, &space, "/").await;
    hub.auth
        .finish_content_session(hub.at(&space).await, &code2, &foreign)
        .await
        .unwrap_err();
    hub.auth
        .finish_content_session(hub.at(&space).await, &code2, &state2)
        .await
        .unwrap_err();
    // An untouched flow still completes.
    hub.auth
        .finish_content_session(hub.at(&space).await, &code, &state)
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
        .finish_content_session(hub.at(&space).await, &code, &state)
        .await
        .unwrap();
    let err = hub
        .auth
        .finish_content_session(hub.at(&space).await, &code, &state)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);

    // Of many callbacks at once, one gets the session.
    let (state, code) = hub.code_for(&signed_in, &space, "/").await;
    let mut tasks = Vec::new();
    let at = hub.at(&space).await;
    for _ in 0..8 {
        let (auth, state, code) = (hub.auth.clone(), state.clone(), code.clone());
        tasks.push(tokio::spawn(async move {
            auth.finish_content_session(at, &code, &state).await.is_ok()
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
            .finish_content_session(hub.at(&space).await, &AuthCode::new(unknown), &state)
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
        .finish_content_session(hub.at(&other).await, &code, &sales_state)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);

    let (_, code) = hub.code_for(&signed_in, &sales, "/").await;
    let other_state = hub
        .auth
        .begin_content_session(hub.at(&other).await, &ReturnPath::root())
        .state;
    let err = hub
        .auth
        .finish_content_session(hub.at(&other).await, &code, &other_state)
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
        .finish_content_session(hub.at(&space).await, &code, &state)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);

    // One millisecond earlier it is still good.
    let (state, code) = hub.code_for(&signed_in, &space, "/").await;
    hub.clock.advance(CODE_LIFE - 1);
    hub.auth
        .finish_content_session(hub.at(&space).await, &code, &state)
        .await
        .unwrap();

    // A state older than its cookie's ten minutes starts nothing.
    let old = hub
        .auth
        .begin_content_session(hub.at(&space).await, &ReturnPath::root());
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
        .finish_content_session(hub.at(&space).await, &code, &state)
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
            .finish_content_session(hub.at(&space).await, &code, &state)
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
            .finish_content_session(hub.at(&space).await, &code, &state)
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
        .begin_content_session(hub.at(&space).await, &ReturnPath::root())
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
        .begin_content_session(
            Place {
                space_id: nowhere,
                address_id: AddressId::new(),
            },
            &ReturnPath::root(),
        )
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

/// The proxy closes a WebSocket when the credential it was opened with
/// ends, so the viewer carries that end.
#[tokio::test]
async fn a_viewer_carries_the_end_of_its_credential() {
    let hub = hub().await;
    let user = hub.user("alice", ServerRole::Publisher).await;
    let space = hub.space("sales", &user, Visibility::Private).await;
    let signed_in = hub.sign_in("alice").await;
    let content = hub.content_session(&signed_in, &space).await;
    let decider = hub.auth.decider();
    // The sign-in session ends before its content session: after twelve
    // hours without use.
    let viewer = decider.session(&content).await.unwrap();
    assert_eq!(viewer.ends_at, Some(signed_in.session.expires_at));
    let alice = hub.principal(&user).await;
    let issued = hub
        .auth
        .create_token(
            &alice,
            NewToken {
                label: "ci".into(),
                scopes: entries(vec![TokenScope::Read]),
                expires_at: Some(hub.now() + HOUR),
                user: None,
            },
        )
        .await
        .unwrap();
    let viewer = decider
        .token(&TokenValue::new(&issued.value))
        .await
        .unwrap();
    assert_eq!(viewer.ends_at, Some(hub.now() + HOUR));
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
                scopes: entries(vec![TokenScope::DEPLOY, TokenScope::Read, TokenScope::Read]),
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
    let alice_user = hub.user("alice", ServerRole::Publisher).await;
    let alice = hub.principal(&alice_user).await;
    let new = |expires_at| NewToken {
        label: "ci".into(),
        scopes: entries(vec![TokenScope::Read]),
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

    // The session of the start is an hour old: a token is made with a
    // session that signed in just now (DB-17).
    let alice = hub.principal(&alice_user).await;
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
async fn an_expiry_just_beyond_the_maximum_is_clamped_and_one_further_is_refused() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let alice = hub.principal(&alice).await;
    let new = |expires_at| NewToken {
        label: "ci".into(),
        scopes: entries(vec![TokenScope::Read]),
        expires_at: Some(expires_at),
        user: None,
    };
    // `auth.token_max_lifetime` is a year by default. A client whose clock
    // runs a few minutes ahead asks for a little more.
    let max = hub.now() + 365 * DAY;
    for asked in [max, max + 1, max + crate::token::EXPIRY_SLACK] {
        let issued = hub.auth.create_token(&alice, new(asked)).await.unwrap();
        assert_eq!(issued.token.expires_at, max, "{asked}");
    }
    let err = hub
        .auth
        .create_token(&alice, new(max + crate::token::EXPIRY_SLACK + 1))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RequestInvalid);
    // An earlier expiry is kept as it was asked.
    let issued = hub
        .auth
        .create_token(&alice, new(hub.now() + 10 * DAY))
        .await
        .unwrap();
    assert_eq!(issued.token.expires_at, hub.now() + 10 * DAY);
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
        scopes: entries(scopes),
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
                scopes: entries(vec![TokenScope::Deploy {
                    space: Some(sales.name.clone()),
                }]),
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
        decider
            .may_open(Visitor::Viewer(&viewer), hub.at(&sales).await)
            .await,
        AccessDecision::Allow
    );
    assert_eq!(
        decider
            .may_open(Visitor::Viewer(&viewer), hub.at(&other).await)
            .await,
        AccessDecision::Deny
    );
}

/// The proxy asks a token's entries for `space.open`, in the space that
/// the entry names.
#[tokio::test]
async fn the_proxy_opens_only_the_space_an_entry_names() {
    let hub = hub().await;
    let owner = hub.user("pub-owner", ServerRole::Publisher).await;
    let root = hub.user("root", ServerRole::Admin).await;
    let sales = hub.space("sales", &owner, Visibility::Private).await;
    let other = hub.space("other", &owner, Visibility::Private).await;
    let open = hub.space("open", &owner, Visibility::Public).await;
    let admin = hub.principal(&root).await;
    let role = hub
        .auth
        .create_role(
            &admin,
            crate::NewRole {
                kind: openseat_types::permissions::RoleKind::Space,
                name: "log-reader".to_owned(),
                description: String::new(),
                permissions: vec!["space.open".to_owned()],
                reach: None,
                every_space: None,
            },
        )
        .await
        .unwrap();
    let of_role = format!("space-role:{}:sales", role.key);
    let gone = format!("space-role:{}:sales", openseat_types::id::RoleId::new());
    use AccessDecision::{Allow, Deny};
    let principal = hub.principal(&owner).await;
    for (entry, on_sales, on_other) in [
        ("space.logs.read:sales", Allow, Deny),
        (of_role.as_str(), Allow, Deny),
        ("server.users.read", Deny, Deny),
        (gone.as_str(), Deny, Deny),
        ("read", Allow, Allow),
    ] {
        let issued = hub
            .auth
            .create_token(
                &principal,
                NewToken {
                    label: "ci".into(),
                    scopes: entries(vec![TokenScope::Read]),
                    expires_at: None,
                    user: None,
                },
            )
            .await
            .unwrap();
        openseat_store::testing_roles::write_token_scopes(&hub.store, issued.token.id, &[entry])
            .await
            .unwrap();
        let decider = hub.auth.decider();
        let viewer = decider
            .token(&TokenValue::new(&issued.value))
            .await
            .unwrap_or_else(|| panic!("{entry}: no viewer"));
        for (space, wanted) in [(&sales, on_sales), (&other, on_other), (&open, Allow)] {
            assert_eq!(
                decider
                    .may_open(Visitor::Viewer(&viewer), hub.at(space).await)
                    .await,
                wanted,
                "{entry} on {}",
                space.name
            );
        }
    }
}

/// The stored mark of a change token is no scope entry: it authenticates
/// nothing, on a route or at the proxy.
#[tokio::test]
async fn the_change_token_of_a_password_is_still_no_credential() {
    let hub = hub().await;
    let root = hub.user("root", ServerRole::Admin).await;
    let admin = hub.principal(&root).await;
    let created = hub
        .auth
        .create_user(&admin, "bob", None, ServerRole::Publisher)
        .await
        .unwrap();
    let err = hub
        .auth
        .sign_in("bob", &created.password, addr(A))
        .await
        .unwrap_err();
    let change: PasswordChangeRequired = serde_json::from_value(err.detail.unwrap()).unwrap();
    let err = hub
        .auth
        .authenticate_bearer(&change.change_token, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
    assert!(
        hub.auth
            .decider()
            .token(&TokenValue::new(&change.change_token))
            .await
            .is_none()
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
        provider: None,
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
async fn the_last_administrator_and_anyone_else_cannot_demote_disabled_or_deleted() {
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
        assert_eq!(err.code, ErrorCode::UserSelfLockout);
    }
    let err = hub
        .auth
        .delete_user(&admin, root.id, root.revision)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::UserSelfLockout);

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
async fn an_administrator_cannot_lock_themselves_out_even_with_another_administrator() {
    let hub = hub().await;
    let root = hub.user("root", ServerRole::Admin).await;
    let other = hub.user("other", ServerRole::Admin).await;
    let admin = hub.principal(&root).await;
    for change in [
        UserChange {
            role: Some(ServerRole::Viewer),
            ..UserChange::default()
        },
        UserChange {
            disabled: Some(true),
            ..UserChange::default()
        },
    ] {
        let err = hub
            .auth
            .update_user(&admin, root.id, root.revision, change.clone())
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::UserSelfLockout);
        let err = hub
            .auth
            .check_user_change(&admin, root.id, &change)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::UserSelfLockout);
        // The same change to the other administrator is allowed (checked,
        // not written).
        hub.auth
            .check_user_change(&admin, other.id, &change)
            .await
            .unwrap();
    }
    let err = hub
        .auth
        .delete_user(&admin, root.id, root.revision)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::UserSelfLockout);
    // Still an administrator, and still enabled.
    let kept = hub.store.user(root.id).await.unwrap().unwrap();
    assert_eq!(kept.role, ServerRole::Admin);
    assert!(!kept.disabled);
    // Allowed: staying an administrator, a password reset, a role "change"
    // to the same role, and the change of another administrator.
    hub.auth
        .update_user(
            &admin,
            root.id,
            root.revision,
            UserChange {
                role: Some(ServerRole::Admin),
                ..UserChange::default()
            },
        )
        .await
        .unwrap();
    let root = hub.store.user(root.id).await.unwrap().unwrap();
    hub.auth
        .reset_password(&admin, root.id, root.revision)
        .await
        .unwrap();
    hub.auth
        .update_user(
            &admin,
            other.id,
            other.revision,
            UserChange {
                disabled: Some(true),
                ..UserChange::default()
            },
        )
        .await
        .unwrap();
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
        .reset_password(&publisher, root.id, root.revision)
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
    let reset = hub
        .auth
        .reset_password(
            &admin,
            alice.id,
            hub.store.user(alice.id).await.unwrap().unwrap().revision,
        )
        .await
        .unwrap();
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
        .begin_content_session(hub.at(&space).await, &ReturnPath::root())
        .state;
    let denied = hub
        .auth
        .authorize(Some(&bob_in.value), space.id, &state)
        .await
        .unwrap();
    assert_eq!(denied, Authorized::Denied);
    assert_eq!(
        decider
            .may_open(Visitor::Anonymous, hub.at(&space).await)
            .await,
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
            &[],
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
            &[],
        )
        .await
        .unwrap();
    let content = hub.content_session(&bob_in, &space).await;
    let viewer = decider.session(&content).await.unwrap();
    assert_eq!(viewer.groups, ["team"]);
    assert_eq!(
        decider
            .may_open(Visitor::Viewer(&viewer), hub.at(&space).await)
            .await,
        AccessDecision::Allow
    );

    // Take it away: the content session ends and the viewer is denied.
    let space = hub
        .auth
        .set_access(
            &owner,
            space.id,
            space.revision,
            Visibility::Private,
            &[],
            &[],
        )
        .await
        .unwrap();
    assert!(decider.session(&content).await.is_none());
    assert_eq!(
        decider
            .may_open(Visitor::Viewer(&viewer), hub.at(&space).await)
            .await,
        AccessDecision::Deny
    );

    // Public: anybody.
    let public = hub
        .auth
        .set_access(
            &owner,
            space.id,
            space.revision,
            Visibility::Public,
            &[],
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        decider
            .may_open(Visitor::Anonymous, hub.at(&space).await)
            .await,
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
        .set_access(
            &owner,
            space.id,
            space.revision,
            Visibility::Private,
            &[],
            &[],
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ConflictRevision);
    for bad in [&twice[..], &ghost[..]] {
        let err = hub
            .auth
            .set_access(
                &owner,
                space.id,
                public.revision,
                Visibility::Private,
                bad,
                &[],
            )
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
        cache
            .may_open(Visitor::Viewer(&viewer), hub.at(&space).await)
            .await,
        AccessDecision::Allow
    );
    let after_first = source.reads.load(Ordering::SeqCst);
    assert!(after_first > 0);

    hub.clock.advance(TTL - 1);
    for _ in 0..20 {
        cache.session(&content).await.unwrap();
        cache
            .may_open(Visitor::Viewer(&viewer), hub.at(&space).await)
            .await;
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
    let open = async || {
        cache
            .may_open(Visitor::Viewer(&viewer), hub.at(&space).await)
            .await
    };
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

/// G-3 of the roles design: a member who leaves a group loses its role at
/// once on the node that made the change, and on another one when its cached
/// entry is `access.cache_ttl` old.
#[tokio::test]
async fn leaving_a_group_takes_its_role_away_elsewhere_within_the_ttl() {
    let hub = hub().await;
    let adm = hub.user("adm", ServerRole::Admin).await;
    let vwr = hub.user("vwr", ServerRole::Viewer).await;
    let admin = hub.principal(&adm).await;
    let group = hub
        .auth
        .create_group_with_role(&admin, "publishers", &[vwr.id], Some("publisher"))
        .await
        .unwrap();
    let request = TokenRequest {
        username: "vwr".into(),
        password: PASSWORD.into(),
        label: "laptop".into(),
        admin: false,
        provider: None,
    };
    let token = hub
        .auth
        .exchange_password(&request, addr(A))
        .await
        .unwrap()
        .token;
    let other = hub.second_member().await;
    let publishes = async |member: &Hub| {
        let caller = member.auth.authenticate_bearer(&token, None).await.unwrap();
        crate::access::server_permissions(&caller.subject())
            .contains(openseat_types::permissions::Perm::ServerSpacesCreate)
    };
    assert!(publishes(&hub).await);
    assert!(publishes(&other).await);

    hub.auth
        .update_group_with_role(&admin, group.id, group.revision, "publishers", &[], None)
        .await
        .unwrap();
    assert!(!publishes(&hub).await);
    hub.clock.advance(TTL - 1);
    assert!(publishes(&other).await, "its entry is still good");
    hub.clock.advance(1);
    assert!(!publishes(&other).await);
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
                scopes: entries(vec![TokenScope::Read]),
                expires_at: None,
                user: None,
            },
        )
        .await
        .unwrap();
    let (cache, source) = flaky_cache(&hub, 100);

    let viewer = cache.session(&content).await.unwrap();
    let open = async |space| cache.may_open(Visitor::Viewer(&viewer), space).await;
    assert_eq!(open(hub.at(&private).await).await, AccessDecision::Allow);
    assert_eq!(
        cache
            .may_open(Visitor::Anonymous, hub.at(&public).await)
            .await,
        AccessDecision::Allow
    );
    assert!(matches!(
        cache.token_lookup(&token.value).await,
        TokenLookup::Found(_)
    ));

    source.down.store(true, Ordering::SeqCst);

    // Within the time-to-live nothing is even asked.
    hub.clock.advance(TTL - 1);
    assert_eq!(open(hub.at(&private).await).await, AccessDecision::Allow);
    // Past it, the stale entries serve up to the limit.
    hub.clock.advance(MAX_STALE - TTL + 1);
    assert!(cache.session(&content).await.is_some());
    assert_eq!(open(hub.at(&private).await).await, AccessDecision::Allow);
    assert!(matches!(
        cache.token_lookup(&token.value).await,
        TokenLookup::Found(_)
    ));
    // What was never cached cannot be vouched for.
    assert!(cache.session(&uncached).await.is_none());
    assert_eq!(
        open(hub.at(&unseen).await).await,
        AccessDecision::Unavailable
    );
    // A visitor without a session is not sent to a sign-in that cannot work.
    assert_eq!(
        cache
            .may_open(Visitor::Anonymous, hub.at(&private).await)
            .await,
        AccessDecision::Unavailable
    );

    // One millisecond past the limit.
    hub.clock.advance(1);
    assert!(cache.session(&content).await.is_none());
    assert_eq!(
        open(hub.at(&private).await).await,
        AccessDecision::Unavailable
    );
    assert_eq!(
        cache.token_lookup(&token.value).await,
        TokenLookup::Unavailable
    );
    assert!(cache.token(&TokenValue::new(&token.value)).await.is_none());
    // Public spaces keep serving, for anybody.
    hub.clock.advance(HOUR);
    assert_eq!(
        cache
            .may_open(Visitor::Anonymous, hub.at(&public).await)
            .await,
        AccessDecision::Allow
    );
    assert_eq!(open(hub.at(&public).await).await, AccessDecision::Allow);

    // The database returns: everything works again at the next request.
    source.down.store(false, Ordering::SeqCst);
    let viewer = cache.session(&content).await.unwrap();
    assert_eq!(
        cache
            .may_open(Visitor::Viewer(&viewer), hub.at(&private).await)
            .await,
        AccessDecision::Allow
    );
    assert_eq!(
        cache
            .may_open(Visitor::Anonymous, hub.at(&private).await)
            .await,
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

/// Waits, for at most five seconds, until the use of the token recorded at
/// `at` is in the database.
async fn use_landed(hub: &Hub, id: openseat_types::id::TokenId, at: i64) {
    for _ in 0..500 {
        let stored = hub.store.token(id).await.unwrap().unwrap();
        if stored.last_used_at == Some(at) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the use of a token was not recorded");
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
                scopes: entries(vec![TokenScope::Read]),
                expires_at: None,
                user: None,
            },
        )
        .await
        .unwrap();
    let (cache, source) = flaky_cache(&hub, 100);
    let started = hub.now();

    // The write of a use is made on a task of its own: wait, bounded, for
    // it to land before the clock moves on.
    cache.token_lookup(&token.value).await;
    use_landed(&hub, token.token.id, started).await;
    for _ in 0..50 {
        hub.clock.advance(SECOND);
        cache.token_lookup(&token.value).await;
    }
    assert_eq!(source.token_touches.load(Ordering::SeqCst), 1);
    let stored = hub.store.token(token.token.id).await.unwrap().unwrap();
    assert_eq!(stored.last_used_at, Some(started));

    hub.clock.advance(10 * SECOND);
    cache.token_lookup(&token.value).await;
    use_landed(&hub, token.token.id, started + MINUTE).await;
    let stored = hub.store.token(token.token.id).await.unwrap().unwrap();
    assert_eq!(stored.last_used_at, Some(started + MINUTE));

    // A cache that starts empty reads the time from the row: no new write.
    let (fresh, fresh_source) = flaky_cache(&hub, 100);
    fresh.token_lookup(&token.value).await;
    assert_eq!(fresh_source.token_touches.load(Ordering::SeqCst), 0);
}

/// While the database is slow beyond `access.fetch_timeout`, an entry within
/// `max_stale` is let in (as when the database is down); a token revoked on
/// this node has no entry left, so it is refused, and one never seen is
/// refused too. Mutation caught: a revocation that leaves the entry.
#[tokio::test]
async fn a_token_revoked_here_is_refused_when_the_database_is_slow() {
    let mut config = crate::testing::config();
    config.fetch_timeout = Some(std::time::Duration::from_millis(150));
    let hub = crate::testing::hub_with(config).await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let principal = hub.principal(&alice).await;
    let mut issued = Vec::new();
    for label in ["one", "two"] {
        issued.push(
            hub.auth
                .create_token(
                    &principal,
                    NewToken {
                        label: label.into(),
                        scopes: entries(vec![TokenScope::Read]),
                        expires_at: None,
                        user: None,
                    },
                )
                .await
                .unwrap(),
        );
    }
    // The entries are made under the same cap, which a busy machine can pass
    // without any delay of the test's.
    for token in &issued {
        let mut tries = 0;
        while let Err(e) = hub.auth.authenticate_bearer(&token.value, None).await {
            tries += 1;
            assert_eq!(e.code, ErrorCode::StorageDatabaseUnavailable);
            assert!(tries < 100, "the database never answered in time: {e:?}");
        }
    }
    // Past `cache_ttl`, the database slower than the cap.
    hub.clock.advance(TTL + SECOND);
    hub.auth
        .cache()
        .set_fetch_delay_for_tests(Some(std::time::Duration::from_secs(60)));
    let began = std::time::Instant::now();
    hub.auth
        .authenticate_bearer(&issued[0].value, None)
        .await
        .expect("an entry within max_stale is let in");
    assert!(began.elapsed() < std::time::Duration::from_secs(5));
    // Revoked on this node: the entry is gone, nothing vouches for it.
    hub.auth.cache().set_fetch_delay_for_tests(None);
    hub.auth
        .revoke_token(&principal, issued[0].token.id)
        .await
        .unwrap();
    hub.auth
        .cache()
        .set_fetch_delay_for_tests(Some(std::time::Duration::from_secs(60)));
    let refused = hub
        .auth
        .authenticate_bearer(&issued[0].value, None)
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::StorageDatabaseUnavailable);
    // The other token is still let in on its entry.
    hub.auth
        .authenticate_bearer(&issued[1].value, None)
        .await
        .unwrap();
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
            cache
                .may_open(Visitor::Anonymous, hub.at(&space).await)
                .await,
            AccessDecision::Allow
        );
        spaces.push(space);
    }
    assert_eq!(cache.sizes().spaces, 3);

    // The newest stayed; the oldest made room and is read again when asked.
    let before = source.reads.load(Ordering::SeqCst);
    cache
        .may_open(Visitor::Anonymous, hub.at(&spaces[7]).await)
        .await;
    assert_eq!(source.reads.load(Ordering::SeqCst), before);
    cache
        .may_open(Visitor::Anonymous, hub.at(&spaces[0]).await)
        .await;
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
    assert!(secret.owner.is_user(alice.user_id));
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
        email_verified: false,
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
                provider: None,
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
        provider: None,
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

    hub.auth
        .reset_password(
            &root,
            alice.id,
            hub.store.user(alice.id).await.unwrap().unwrap().revision,
        )
        .await
        .unwrap();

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
    let reset = hub
        .auth
        .reset_password(
            &root,
            alice.id,
            hub.store.user(alice.id).await.unwrap().unwrap().revision,
        )
        .await
        .unwrap();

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
        interactive: false,
        signed_in_at: None,
        form: openseat_types::api::tokens::TokenForm::Hub,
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
        provider: None,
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
        fresh: false,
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
async fn whoever_fills_the_places_of_pending_device_codes_does_not_keep_a_newcomer_out() {
    use crate::device::{MAX_PENDING, MAX_PENDING_PER_NET};
    use openseat_types::api::device::{DevicePollError, DeviceRequest};
    let hub = hub().await;
    let request = DeviceRequest {
        label: "laptop".into(),
        scopes: None,
        fresh: false,
    };
    // One party with many networks takes every place, ten per network,
    // each network in a /48 of its own.
    let nets = MAX_PENDING / MAX_PENDING_PER_NET;
    let mut oldest = None;
    for net in 0..nets {
        for n in 0..MAX_PENDING_PER_NET {
            let from = addr(&format!("2001:db8:{net:x}::{n:x}"));
            let started = hub.auth.device_start(&request, from).await.unwrap();
            oldest.get_or_insert(started.device_code);
        }
        hub.clock.advance(1);
    }
    // Somebody else starts a sign-in all the same, and it waits.
    hub.clock.advance(5_000);
    let newcomer = hub.auth.device_start(&request, addr(A)).await.unwrap();
    assert_eq!(
        hub.auth
            .device_poll(&newcomer.device_code, addr(A))
            .await
            .unwrap()
            .unwrap_err(),
        DevicePollError::AuthorizationPending
    );
    // The place came from the party that held the most: its oldest code
    // has expired.
    assert_eq!(
        hub.auth
            .device_poll(&oldest.unwrap(), addr("2001:db8::1"))
            .await
            .unwrap()
            .unwrap_err(),
        DevicePollError::ExpiredToken
    );
    // And a second newcomer does not take the first one's place.
    hub.auth.device_start(&request, addr(B)).await.unwrap();
    hub.clock.advance(6_000);
    assert_eq!(
        hub.auth
            .device_poll(&newcomer.device_code, addr(A))
            .await
            .unwrap()
            .unwrap_err(),
        DevicePollError::AuthorizationPending
    );
}

#[tokio::test]
async fn the_networks_of_one_wider_network_have_one_share_of_waiting_device_codes() {
    use crate::device::{MAX_PENDING_PER_NET, MAX_PENDING_PER_PREFIX};
    use openseat_types::api::device::DeviceRequest;
    let hub = hub().await;
    let request = DeviceRequest {
        label: "laptop".into(),
        scopes: None,
        fresh: false,
    };
    // Many /64 networks of one /48, each within its own share.
    let nets = MAX_PENDING_PER_PREFIX / MAX_PENDING_PER_NET;
    for net in 0..nets {
        for n in 0..MAX_PENDING_PER_NET {
            hub.auth
                .device_start(&request, addr(&format!("2001:db8:7:{net:x}::{n:x}")))
                .await
                .unwrap();
        }
    }
    // A /64 of that /48 that has started nothing is refused all the same.
    let err = hub
        .auth
        .device_start(&request, addr("2001:db8:7:ffff::1"))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthThrottled);
    // Another /48 is another client.
    hub.auth
        .device_start(&request, addr("2001:db8:8::1"))
        .await
        .unwrap();
    // The same holds for the addresses of one /24 of IPv4.
    for host in 0..nets {
        for _ in 0..MAX_PENDING_PER_NET {
            hub.auth
                .device_start(&request, addr(&format!("203.0.113.{host}")))
                .await
                .unwrap();
        }
    }
    let err = hub
        .auth
        .device_start(&request, addr("203.0.113.200"))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthThrottled);
    hub.auth
        .device_start(&request, addr("203.0.114.1"))
        .await
        .unwrap();
    // Nothing was made to expire for any of this.
    assert_eq!(hub.events.count("device.pending_full"), 0);
}

#[tokio::test]
async fn codes_expire_to_make_room_only_so_fast_and_the_operator_is_told_when_they_do() {
    use crate::device::{EVICTIONS_PER_MINUTE, MAX_PENDING, MAX_PENDING_PER_NET};
    use openseat_types::api::device::DeviceRequest;
    use serde_json::json;
    let hub = hub().await;
    let request = DeviceRequest {
        label: "laptop".into(),
        scopes: None,
        fresh: false,
    };
    for net in 0..MAX_PENDING / MAX_PENDING_PER_NET {
        for n in 0..MAX_PENDING_PER_NET {
            hub.auth
                .device_start(&request, addr(&format!("2001:db8:{net:x}::{n:x}")))
                .await
                .unwrap();
        }
    }
    assert_eq!(hub.events.count("device.pending_full"), 0);
    // Newcomers, each from a wider network of its own: a waiting code
    // expires for each, up to the bound of a minute.
    let newcomer = |n: u64| addr(&format!("198.18.{n}.1"));
    for n in 0..EVICTIONS_PER_MINUTE {
        hub.clock.advance(100);
        hub.auth.device_start(&request, newcomer(n)).await.unwrap();
    }
    // The first made the event at once; the others wait for the next.
    assert_eq!(
        hub.events.details("device.pending_full"),
        [json!({ "evicted": 1, "refused": 0, "max_pending": MAX_PENDING })]
    );
    // Beyond the bound a start is refused, and no code expires for it.
    let err = hub
        .auth
        .device_start(&request, newcomer(EVICTIONS_PER_MINUTE))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthThrottled);
    assert_eq!(err.detail.unwrap()["retry_after_seconds"], 60);
    assert_eq!(hub.events.count("device.pending_full"), 1);
    // A minute later codes may expire again, and the event tells what
    // happened since the one before.
    hub.clock.advance(MINUTE);
    hub.auth
        .device_start(&request, newcomer(EVICTIONS_PER_MINUTE + 1))
        .await
        .unwrap();
    assert_eq!(
        hub.events.details("device.pending_full")[1],
        json!({ "evicted": EVICTIONS_PER_MINUTE, "refused": 1, "max_pending": MAX_PENDING })
    );
}

#[tokio::test]
async fn wrong_passwords_and_wrong_codes_from_one_ipv6_network_are_counted_together() {
    use crate::local::FREE_FAILURES;
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    // Every wrong password from another address of one /64 network.
    for n in 0..FREE_FAILURES {
        let from = addr(&format!("2001:db8:1:2::{n:x}"));
        let err = hub.auth.sign_in("alice", "wrong", from).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthInvalidCredentials, "{n}");
    }
    let err = hub
        .auth
        .sign_in("alice", PASSWORD, addr("2001:db8:1:2:ffff::9"))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthThrottled);
    // Another network is another client.
    hub.auth
        .sign_in("alice", PASSWORD, addr("2001:db8:1:3::1"))
        .await
        .unwrap();

    // The same for the codes typed on the page of `openseat login`.
    let alice = hub.principal(&alice).await;
    for n in 0..FREE_FAILURES {
        let from = addr(&format!("2001:db8:7:7::{n:x}"));
        let err = hub
            .auth
            .device_request(&alice, "ZZZZ-ZZZZ", from)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::RequestInvalid, "{n}");
    }
    let err = hub
        .auth
        .device_request(&alice, "ZZZZ-ZZZZ", addr("2001:db8:7:7:ffff::9"))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthThrottled);
    let err = hub
        .auth
        .device_request(&alice, "ZZZZ-ZZZZ", addr("2001:db8:7:8::1"))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RequestInvalid);
}

#[tokio::test]
async fn deciding_a_device_code_of_ones_own_buys_no_further_guesses() {
    use crate::device::DeviceDecision;
    use crate::local::{ATTEMPT_MEMORY, FIRST_DELAY, FREE_FAILURES};
    use openseat_types::api::device::DeviceRequest;
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let alice = hub.principal(&alice).await;
    let request = DeviceRequest {
        label: "laptop".into(),
        scopes: None,
        fresh: false,
    };
    let guess = || hub.auth.device_request(&alice, "ZZZZ-ZZZZ", addr(A));
    for _ in 1..FREE_FAILURES {
        assert_eq!(guess().await.unwrap_err().code, ErrorCode::RequestInvalid);
    }
    // Alice starts a sign-in herself and decides it, once each way.
    for approve in [true, false] {
        let own = hub.auth.device_start(&request, addr(B)).await.unwrap();
        let decision = hub
            .auth
            .device_decide(&alice, &own.user_code, approve, None, addr(A))
            .await
            .unwrap();
        assert_eq!(matches!(decision, DeviceDecision::Approved(_)), approve);
    }
    // Her wrong codes are counted as before: the next is the fifth, and
    // the one after it waits.
    assert_eq!(guess().await.unwrap_err().code, ErrorCode::RequestInvalid);
    assert_eq!(guess().await.unwrap_err().code, ErrorCode::AuthThrottled);
    // The count goes with time: an hour after the last delay has passed.
    hub.clock.advance(FIRST_DELAY + ATTEMPT_MEMORY - 1);
    hub.auth.sweep().await.unwrap();
    assert_eq!(guess().await.unwrap_err().code, ErrorCode::AuthThrottled);
    hub.clock.advance(2 * FIRST_DELAY + ATTEMPT_MEMORY + 1);
    hub.auth.sweep().await.unwrap();
    for _ in 0..FREE_FAILURES {
        assert_eq!(guess().await.unwrap_err().code, ErrorCode::RequestInvalid);
    }
}

#[tokio::test]
async fn a_device_token_was_signed_in_when_its_code_was_approved_not_when_polled() {
    use openseat_types::api::device::DeviceRequest;
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let alice = hub.principal(&alice).await;
    let request = DeviceRequest {
        label: "laptop".into(),
        scopes: None,
        fresh: false,
    };
    let started = hub.auth.device_start(&request, addr(B)).await.unwrap();
    let approved_at = hub.now();
    hub.auth
        .device_decide(&alice, &started.user_code, true, None, addr(A))
        .await
        .unwrap();
    // The CLI fetches the token much later.
    hub.clock.advance(9 * MINUTE);
    let token = hub
        .auth
        .device_poll(&started.device_code, addr(B))
        .await
        .unwrap()
        .unwrap();
    let p = hub
        .auth
        .authenticate_bearer(&token.token, None)
        .await
        .unwrap();
    assert_eq!(p.signed_in_at, Some(approved_at));
    // Fifteen minutes after the approval, not the poll, it is not recent.
    hub.clock.advance(6 * MINUTE + 1);
    assert_eq!(
        p.require_recent_sign_in(hub.now()).unwrap_err().code,
        ErrorCode::AuthRecentSigninRequired
    );
}

/// Approves a new device code of `request` as `actor` and gives the
/// principal of the token the CLI then collects.
async fn device_token_of(
    hub: &Hub,
    actor: &crate::Principal,
    request: &openseat_types::api::device::DeviceRequest,
    password: Option<&str>,
) -> openseat_types::Result<crate::Principal> {
    use crate::device::DeviceDecision;
    let started = hub.auth.device_start(request, addr(B)).await.unwrap();
    let decision = hub
        .auth
        .device_decide(actor, &started.user_code, true, password, addr(A))
        .await?;
    assert!(
        matches!(decision, DeviceDecision::Approved(_)),
        "{decision:?}"
    );
    let token = hub
        .auth
        .device_poll(&started.device_code, addr(B))
        .await
        .unwrap()
        .unwrap();
    Ok(hub
        .auth
        .authenticate_bearer(&token.token, None)
        .await
        .unwrap())
}

#[tokio::test]
async fn a_device_token_is_recent_only_when_its_approval_proved_a_recent_sign_in() {
    use openseat_types::api::device::DeviceRequest;
    let hub = hub_with(with_connect()).await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let ordinary = DeviceRequest {
        label: "laptop".into(),
        scopes: None,
        fresh: false,
    };
    // A session signed in with a password five minutes ago: the token
    // takes that sign-in, and no later one.
    let signed_in_at = hub.now();
    let session = hub.principal(&alice).await;
    hub.clock.advance(5 * MINUTE);
    let p = device_token_of(&hub, &session, &ordinary, None)
        .await
        .unwrap();
    assert_eq!(p.signed_in_at, Some(signed_in_at));
    p.require_recent_sign_in(hub.now()).unwrap();
    hub.clock.advance(10 * MINUTE + 1);
    assert_eq!(
        p.require_recent_sign_in(hub.now()).unwrap_err().code,
        ErrorCode::AuthRecentSigninRequired
    );

    // The same session, now 15 minutes old: say, a cookie taken from the
    // browser. Approving needs the password typed again (DB-23); without
    // it nothing is approved.
    let err = device_token_of(&hub, &session, &ordinary, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);

    // A session that records no sign-in, as one from a provider's own
    // session: the same.
    let mut stored = hub
        .store
        .session(session.session.unwrap())
        .await
        .unwrap()
        .unwrap();
    stored.id = openseat_types::id::SessionId::new();
    stored.value_hash = openseat_secrets::token_hash(&"n".repeat(43));
    stored.signed_in_at = None;
    stored.created_at = hub.now();
    stored.last_seen_at = hub.now();
    hub.store.insert_session(&stored).await.unwrap();
    let unproved = hub
        .auth
        .authenticate_session(&"n".repeat(43), None)
        .await
        .unwrap();
    let p = device_token_of(&hub, &unproved, &ordinary, None)
        .await
        .unwrap();
    assert_eq!(p.signed_in_at, None);
    // It is the person's own all the same (RS9), which says whose work a
    // request is and opens nothing that needs a fresh sign-in.
    assert!(p.login_token);
    assert!(p.require_recent_sign_in(hub.now()).is_err());
    let plain = crate::Principal {
        login_token: false,
        ..p.clone()
    };
    for (marked, unmarked) in [
        (
            p.require_fresh_session_proof(hub.now()),
            plain.require_fresh_session_proof(hub.now()),
        ),
        (
            p.require_recent_sign_in(hub.now()),
            plain.require_recent_sign_in(hub.now()),
        ),
    ] {
        assert_eq!(marked.map_err(|e| e.code), unmarked.map_err(|e| e.code));
    }
    // A token that this one makes for a program is nobody's.
    let made = hub
        .auth
        .create_token(
            &p,
            NewToken {
                label: "ci".into(),
                scopes: vec![TokenScope::Read.into()],
                expires_at: None,
                user: None,
            },
        )
        .await
        .unwrap();
    assert!(!made.token.interactive);
    let ci = hub.auth.authenticate_bearer(&made.value, None).await;
    assert!(!ci.unwrap().login_token);
    // So the token is not recent, and cannot make a Connect-form token.
    let err = p.require_recent_sign_in(hub.now()).unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthRecentSigninRequired);
    assert!(
        err.message.contains("openseat login --fresh"),
        "{}",
        err.message
    );
    assert!(err.message.contains("not recent"), "{}", err.message);
    let made = hub
        .auth
        .create_connect_token(&p, connect_new(vec![], None), recent)
        .await
        .unwrap_err();
    assert_eq!(made.code, ErrorCode::AuthRecentSigninRequired);

    // `openseat login --fresh`: the page asks for the password, and then
    // the token is recent, whatever the session.
    let fresh = DeviceRequest {
        fresh: true,
        ..ordinary.clone()
    };
    let started = hub.auth.device_start(&fresh, addr(B)).await.unwrap();
    let view = hub
        .auth
        .device_request(&unproved, &started.user_code, addr(A))
        .await
        .unwrap();
    assert!(view.fresh);
    assert_eq!(view.admin, crate::device::AdminGrant::Password);
    for wrong in [None, Some("not the password")] {
        let err = hub
            .auth
            .device_decide(&unproved, &started.user_code, true, wrong, addr(A))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthInvalidCredentials, "{wrong:?}");
    }
    let p = device_token_of(&hub, &unproved, &fresh, Some(PASSWORD))
        .await
        .unwrap();
    assert_eq!(p.signed_in_at, Some(hub.now()));
    p.require_recent_sign_in(hub.now()).unwrap();
    hub.auth
        .create_connect_token(&p, connect_new(vec![], None), recent)
        .await
        .unwrap();
    // An ordinary request is approved without a password by a session that
    // began at most five minutes ago.
    let started = hub.auth.device_start(&ordinary, addr(B)).await.unwrap();
    let view = hub
        .auth
        .device_request(&unproved, &started.user_code, addr(A))
        .await
        .unwrap();
    assert_eq!(view.admin, crate::device::AdminGrant::SessionRecent);
}

#[tokio::test]
async fn a_label_with_invisible_characters_is_stored_without_them() {
    use openseat_store::repo::ProviderRepo;
    use openseat_types::api::device::{DeviceRequest, normalize_user_code};
    let hub = hub().await;
    let request = DeviceRequest {
        label: "ci\u{202E}nimda\u{200B}  server\n".into(),
        scopes: None,
        fresh: false,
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
                scopes: entries(vec![TokenScope::Read]),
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
        principal.scopes = Some(scopes.into_iter().map(Into::into).collect());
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

// ------------------------------------------------- addresses (2a.3) ----

/// The address and the code of the redirect that `authorize` answers.
async fn authorized(
    hub: &Hub,
    signed_in: &crate::session::SignIn,
    space: &openseat_store::model::Space,
    state: &StateValue,
) -> (String, AuthCode) {
    let outcome = hub
        .auth
        .authorize(Some(&signed_in.value), space.id, state)
        .await
        .unwrap();
    let Authorized::Redirect(url) = outcome else {
        panic!("{outcome:?}");
    };
    let (address, query) = url.as_str().split_once('?').unwrap();
    let code = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("code="))
        .unwrap();
    (address.to_owned(), AuthCode::new(code))
}

#[tokio::test]
async fn the_flow_returns_to_the_address_the_request_came_in_on() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let at_alias = hub.alias(&space, "shop").await;
    let signed_in = hub.sign_in("alice").await;
    let decider = hub.auth.decider();

    let start = decider
        .begin_content_session(at_alias, &ReturnPath::new("/report").unwrap())
        .await;
    let (address, code) = authorized(&hub, &signed_in, &space, &start.state).await;
    assert_eq!(address, "https://shop.example-apps.com/.openseat/callback");
    let grant = decider
        .finish_content_session(at_alias, &code, &start.state)
        .await
        .unwrap();
    assert_eq!(grant.return_path.as_str(), "/report");

    // And a flow that began at the name returns to the name.
    let start = decider
        .begin_content_session(hub.at(&space).await, &ReturnPath::root())
        .await;
    let (address, _) = authorized(&hub, &signed_in, &space, &start.state).await;
    assert_eq!(address, "https://sales.example-apps.com/.openseat/callback");
}

#[tokio::test]
async fn a_content_session_for_one_address_is_not_accepted_at_another_address_of_the_space() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let at_name = hub.at(&space).await;
    let at_alias = hub.alias(&space, "shop").await;
    let signed_in = hub.sign_in("alice").await;
    let decider = hub.auth.decider();

    let start = decider
        .begin_content_session(at_alias, &ReturnPath::root())
        .await;
    let (_, code) = authorized(&hub, &signed_in, &space, &start.state).await;
    let for_alias = decider
        .finish_content_session(at_alias, &code, &start.state)
        .await
        .unwrap()
        .session;
    let for_name = hub.content_session(&signed_in, &space).await;

    let viewer = decider.session(&for_alias).await.unwrap();
    assert_eq!(
        viewer.credential,
        Credential::ContentSession {
            id: match viewer.credential {
                Credential::ContentSession { id, .. } => id,
                Credential::Token { .. } => unreachable!(),
            },
            scope: SessionScope::Address(at_alias),
        }
    );
    assert_eq!(
        decider.may_open(Visitor::Viewer(&viewer), at_alias).await,
        AccessDecision::Allow
    );
    assert_eq!(
        decider.may_open(Visitor::Viewer(&viewer), at_name).await,
        AccessDecision::Deny
    );
    let viewer = decider.session(&for_name).await.unwrap();
    assert_eq!(
        decider.may_open(Visitor::Viewer(&viewer), at_name).await,
        AccessDecision::Allow
    );
    assert_eq!(
        decider.may_open(Visitor::Viewer(&viewer), at_alias).await,
        AccessDecision::Deny
    );
}

#[tokio::test]
async fn a_code_for_one_address_is_refused_at_another_address_of_the_space() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let at_name = hub.at(&space).await;
    let at_alias = hub.alias(&space, "shop").await;
    let signed_in = hub.sign_in("alice").await;
    let decider = hub.auth.decider();

    // The state and the code of a flow at the alias, presented at the name.
    let start = decider
        .begin_content_session(at_alias, &ReturnPath::root())
        .await;
    let (_, code) = authorized(&hub, &signed_in, &space, &start.state).await;
    let err = decider
        .finish_content_session(at_name, &code, &start.state)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);

    // A code of a flow at the alias with the state of a flow at the name.
    let for_name = decider
        .begin_content_session(at_name, &ReturnPath::root())
        .await;
    let for_alias = decider
        .begin_content_session(at_alias, &ReturnPath::root())
        .await;
    let (_, code) = authorized(&hub, &signed_in, &space, &for_alias.state).await;
    for at in [at_name, at_alias] {
        let err = decider
            .finish_content_session(at, &code, &for_name.state)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthForbidden);
    }
}

#[tokio::test]
async fn a_flow_does_not_return_to_an_address_that_left_the_space() {
    use openseat_store::repo::AddressRepo;

    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let other = hub.space("other", &alice, Visibility::Private).await;
    let at_alias = hub.alias(&space, "shop").await;
    let signed_in = hub.sign_in("alice").await;

    let start = hub
        .auth
        .begin_content_session(at_alias, &ReturnPath::root());
    // A state names its space: it is not good for another one.
    let err = hub
        .auth
        .authorize(Some(&signed_in.value), other.id, &start.state)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RequestInvalid);

    // The alias is removed and given to the other space while the browser
    // is at the sign-in page.
    hub.store
        .delete_address(space.id, "shop", hub.now())
        .await
        .unwrap()
        .unwrap();
    hub.alias(&other, "shop").await;
    let err = hub
        .auth
        .authorize(Some(&signed_in.value), space.id, &start.state)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RequestInvalid);

    // A state that names an address of another space is refused too.
    let mixed = hub.auth.begin_content_session(
        Place {
            space_id: space.id,
            address_id: hub.at(&other).await.address_id,
        },
        &ReturnPath::root(),
    );
    let err = hub
        .auth
        .authorize(Some(&signed_in.value), space.id, &mixed.state)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RequestInvalid);
}

fn host_mode() -> crate::AuthConfig {
    let mut config = config();
    config.space_origins = crate::SpaceOrigins {
        scheme: "https".into(),
        addressing: Addressing::Host {
            content_host: "apps.example-apps.com".into(),
        },
        port: None,
        domain_port: None,
    };
    config
}

/// What `authorize` answers in `host` mode: the form's target and its two
/// fields.
async fn posted(
    hub: &Hub,
    signed_in: &crate::session::SignIn,
    space: &openseat_store::model::Space,
    state: &StateValue,
) -> (String, AuthCode, StateValue) {
    let outcome = hub
        .auth
        .authorize(Some(&signed_in.value), space.id, state)
        .await
        .unwrap();
    let Authorized::Post {
        action,
        code,
        state,
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    (action.as_str().to_owned(), code, state)
}

#[tokio::test]
async fn in_host_mode_the_code_is_posted_to_the_root_of_the_content_host_and_is_in_no_address() {
    let hub = hub_with(host_mode()).await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let at_alias = hub.alias(&space, "shop").await;
    let signed_in = hub.sign_in("alice").await;

    let start = hub.auth.begin_content_session(
        hub.at(&space).await,
        &ReturnPath::new("/s/sales/report?x=1").unwrap(),
    );
    let (action, code, state) = posted(&hub, &signed_in, &space, &start.state).await;
    // The callback is outside every space's prefix, and carries nothing.
    assert_eq!(action, "https://apps.example-apps.com/.openseat/callback");
    assert_eq!(state, start.state);
    let grant = hub.auth.finish_host_session(&code, &state).await.unwrap();
    assert_eq!(grant.front, "/s/sales/");
    assert_eq!(grant.return_path.as_str(), "/s/sales/report?x=1");

    // An alias is served directly under the root of the content host.
    let start = hub
        .auth
        .begin_content_session(at_alias, &ReturnPath::root());
    let (action, code, state) = posted(&hub, &signed_in, &space, &start.state).await;
    assert_eq!(action, "https://apps.example-apps.com/.openseat/callback");
    let grant = hub.auth.finish_host_session(&code, &state).await.unwrap();
    assert_eq!(grant.front, "/shop/");
}

#[tokio::test]
async fn in_host_mode_a_code_is_used_up_by_its_first_presentation_whatever_came_with_it() {
    use openseat_store::repo::AddressRepo;
    let hub = hub_with(host_mode()).await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let other = hub.space("other", &alice, Visibility::Private).await;
    let signed_in = hub.sign_in("alice").await;
    let at = hub.at(&space).await;
    let refused = |outcome: openseat_types::Result<openseat_types::ports::HostSessionGrant>| {
        assert_eq!(outcome.unwrap_err().code, ErrorCode::AuthForbidden);
    };

    // With another flow's state, with no state, with a state nobody
    // signed: refused, and the code is gone for the right state too.
    let foreign = hub
        .auth
        .begin_content_session(hub.at(&other).await, &ReturnPath::root());
    for wrong in [
        foreign.state.clone(),
        StateValue::new(""),
        StateValue::new("made.up"),
    ] {
        let start = hub.auth.begin_content_session(at, &ReturnPath::root());
        let (_, code, state) = posted(&hub, &signed_in, &space, &start.state).await;
        refused(hub.auth.finish_host_session(&code, &wrong).await);
        refused(hub.auth.finish_host_session(&code, &state).await);
    }

    // A second presentation of a code that worked.
    let start = hub.auth.begin_content_session(at, &ReturnPath::root());
    let (_, code, state) = posted(&hub, &signed_in, &space, &start.state).await;
    hub.auth.finish_host_session(&code, &state).await.unwrap();
    refused(hub.auth.finish_host_session(&code, &state).await);

    // The callback of an address is no way in: it burns the code too.
    let start = hub.auth.begin_content_session(at, &ReturnPath::root());
    let (_, code, state) = posted(&hub, &signed_in, &space, &start.state).await;
    let err = hub
        .auth
        .finish_content_session(at, &code, &state)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);
    refused(hub.auth.finish_host_session(&code, &state).await);

    // Signed out between the two steps.
    let start = hub.auth.begin_content_session(at, &ReturnPath::root());
    let (_, code, state) = posted(&hub, &signed_in, &space, &start.state).await;
    hub.auth.sign_out(signed_in.session.id).await.unwrap();
    refused(hub.auth.finish_host_session(&code, &state).await);

    // An alias removed between the two steps.
    let signed_in = hub.sign_in("alice").await;
    let at_alias = hub.alias(&space, "shop").await;
    let start = hub
        .auth
        .begin_content_session(at_alias, &ReturnPath::root());
    let (_, code, state) = posted(&hub, &signed_in, &space, &start.state).await;
    hub.store
        .delete_address(space.id, "shop", hub.now())
        .await
        .unwrap();
    refused(hub.auth.finish_host_session(&code, &state).await);
}

#[tokio::test]
async fn where_spaces_have_hosts_of_their_own_nothing_is_exchanged_at_a_root_callback() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let signed_in = hub.sign_in("alice").await;
    let (state, code) = hub.code_for(&signed_in, &space, "/").await;
    let err = hub
        .auth
        .finish_host_session(&code, &state)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);
    // And the code is used up.
    let err = hub
        .auth
        .finish_content_session(hub.at(&space).await, &code, &state)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);
}

#[tokio::test]
async fn in_host_mode_one_content_session_serves_the_host_and_access_is_decided_per_space() {
    let hub = hub_with(host_mode()).await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let bob = hub.user("bob", ServerRole::Viewer).await;
    let sales = hub.space("sales", &alice, Visibility::Private).await;
    let open_to_bob = hub.space("reports", &alice, Visibility::Private).await;
    hub.grant(&open_to_bob, RulePrincipal::User(bob.id), SpaceRole::Viewer)
        .await;
    let at_alias = hub.alias(&open_to_bob, "weekly").await;
    let signed_in = hub.sign_in("bob").await;
    let decider = hub.auth.decider();

    let content = hub.content_session(&signed_in, &open_to_bob).await;
    let viewer = decider.session(&content).await.unwrap();
    assert!(matches!(
        viewer.credential,
        Credential::ContentSession {
            scope: SessionScope::Host,
            ..
        }
    ));
    // The stored session names no space.
    let hash = openseat_secrets::token_hash(content.expose());
    let stored = hub
        .store
        .content_session_by_hash(&hash)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.at, None);

    // Good at every address of a space the user may open.
    for at in [hub.at(&open_to_bob).await, at_alias] {
        assert_eq!(
            decider.may_open(Visitor::Viewer(&viewer), at).await,
            AccessDecision::Allow
        );
    }
    // And never at a space the user may not open.
    assert_eq!(
        decider
            .may_open(Visitor::Viewer(&viewer), hub.at(&sales).await)
            .await,
        AccessDecision::Deny
    );
    // Access that is taken away ends at once on this node, though the
    // session stays.
    let admin = hub.user("root", ServerRole::Admin).await;
    let admin = hub.principal(&admin).await;
    hub.auth
        .set_access(
            &admin,
            open_to_bob.id,
            open_to_bob.revision,
            Visibility::Private,
            &[],
            &[],
        )
        .await
        .unwrap();
    assert!(decider.session(&content).await.is_some());
    assert_eq!(
        decider
            .may_open(Visitor::Viewer(&viewer), hub.at(&open_to_bob).await)
            .await,
        AccessDecision::Deny
    );
}

#[tokio::test]
async fn a_session_of_the_whole_host_opens_nothing_outside_host_mode() {
    let hub = hub_with(host_mode()).await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let signed_in = hub.sign_in("alice").await;
    let content = hub.content_session(&signed_in, &space).await;

    // The same database behind a server that is not in host mode, as
    // after a change of `content.mode`.
    let (cache, _) = flaky_cache(&hub, 100);
    let viewer = cache.session(&content).await.unwrap();
    assert_eq!(
        cache
            .may_open(Visitor::Viewer(&viewer), hub.at(&space).await)
            .await,
        AccessDecision::Deny
    );
    let cache = cache.with_host_wide_sessions(true);
    assert_eq!(
        cache
            .may_open(Visitor::Viewer(&viewer), hub.at(&space).await)
            .await,
        AccessDecision::Allow
    );
}

#[tokio::test]
async fn a_change_of_a_group_or_of_an_account_through_the_api_is_not_hidden_by_the_cache() {
    let hub = hub().await;
    let root = hub.user("root", ServerRole::Admin).await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let bob = hub.user("bob", ServerRole::Viewer).await;
    let cleo = hub.user("cleo", ServerRole::Viewer).await;
    let team = hub.group("team", &[&bob, &cleo]).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    hub.grant(&space, RulePrincipal::Group(team.id), SpaceRole::Viewer)
        .await;
    let admin = hub.principal(&root).await;
    let decider = hub.auth.decider();
    let at = hub.at(&space).await;

    // Every entry concerned is in the cache and young.
    let mut viewers = Vec::new();
    for name in ["bob", "cleo"] {
        let signed_in = hub.sign_in(name).await;
        let content = hub.content_session(&signed_in, &space).await;
        let viewer = decider.session(&content).await.unwrap();
        assert_eq!(
            decider.may_open(Visitor::Viewer(&viewer), at).await,
            AccessDecision::Allow
        );
        viewers.push(viewer);
    }

    // Bob leaves the group: the next question, of a request or of the
    // watch over the instances of single users, has the new answer.
    hub.auth
        .update_group(&admin, team.id, team.revision, "team", &[cleo.id])
        .await
        .unwrap();
    assert_eq!(
        decider.may_open(Visitor::Viewer(&viewers[0]), at).await,
        AccessDecision::Deny
    );
    assert_eq!(decider.user_may_open(bob.id, space.id).await, Some(false));
    assert_eq!(decider.user_may_open(cleo.id, space.id).await, Some(true));

    // Cleo is disabled.
    let change = UserChange {
        disabled: Some(true),
        ..UserChange::default()
    };
    hub.auth
        .update_user(&admin, cleo.id, cleo.revision, change)
        .await
        .unwrap();
    assert_eq!(decider.user_may_open(cleo.id, space.id).await, Some(false));
    assert_eq!(
        decider.may_open(Visitor::Viewer(&viewers[1]), at).await,
        AccessDecision::Deny
    );
}

#[tokio::test]
async fn the_user_of_an_instance_is_checked_without_a_session() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let bob = hub.user("bob", ServerRole::Viewer).await;
    let carol = hub.user("carol", ServerRole::Viewer).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    hub.grant(&space, RulePrincipal::User(bob.id), SpaceRole::Viewer)
        .await;
    let (cache, source) = flaky_cache(&hub, 100);

    assert_eq!(cache.user_may_open(alice.id, space.id).await, Some(true));
    assert_eq!(cache.user_may_open(bob.id, space.id).await, Some(true));
    assert_eq!(cache.user_may_open(carol.id, space.id).await, Some(false));
    // An account or a space that does not exist.
    assert_eq!(
        cache
            .user_may_open(openseat_types::id::UserId::new(), space.id)
            .await,
        Some(false)
    );
    assert_eq!(
        cache.user_may_open(bob.id, SpaceId::new()).await,
        Some(false)
    );

    // The rule is removed, and the account disabled, behind the cache's
    // back, as by another process. A request is decided on the entries
    // read before for as long as they are young.
    let bob_in = hub.sign_in("bob").await;
    let bob_session = hub.content_session(&bob_in, &space).await;
    let bob_viewer = cache.session(&bob_session).await.unwrap();
    let at = hub.at(&space).await;
    assert_eq!(
        cache.may_open(Visitor::Viewer(&bob_viewer), at).await,
        AccessDecision::Allow
    );
    use openseat_store::repo::AccessRepo;
    hub.store
        .delete_access_rule(space.id, RulePrincipal::User(bob.id))
        .await
        .unwrap();
    let mut disabled = hub.store.user(alice.id).await.unwrap().unwrap();
    disabled.disabled = true;
    hub.store.update_user(&disabled).await.unwrap();
    assert_eq!(
        cache.may_open(Visitor::Viewer(&bob_viewer), at).await,
        AccessDecision::Allow
    );
    // This question is answered from the database, at once, and the
    // answer is what the next request is decided on: a user whose
    // instance is stopped on it does not get another on an old entry.
    assert_eq!(cache.user_may_open(bob.id, space.id).await, Some(false));
    assert_eq!(cache.user_may_open(alice.id, space.id).await, Some(false));
    assert_eq!(
        cache.may_open(Visitor::Viewer(&bob_viewer), at).await,
        AccessDecision::Deny
    );

    // Without the database, and past the time an entry is trusted, the
    // answer is not known. Nothing is stopped on such an answer.
    source.down.store(true, Ordering::SeqCst);
    assert_eq!(cache.user_may_open(carol.id, space.id).await, Some(false));
    hub.clock.advance(MAX_STALE + 1);
    assert_eq!(cache.user_may_open(bob.id, space.id).await, None);
}

#[tokio::test]
async fn in_host_mode_a_custom_domain_gets_its_code_in_a_redirect_and_a_session_of_its_own() {
    let hub = hub_with(host_mode()).await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let at_domain = hub.domain(&space, "sales.example.org").await;
    let signed_in = hub.sign_in("alice").await;

    // The domain is a host of its own: the Hub sends the code back to it
    // in the redirect, as on a space's host in `subdomain` mode.
    let start = hub
        .auth
        .begin_content_session(at_domain, &ReturnPath::new("/report").unwrap());
    let outcome = hub
        .auth
        .authorize(Some(&signed_in.value), space.id, &start.state)
        .await
        .unwrap();
    let Authorized::Redirect(url) = outcome else {
        panic!("{outcome:?}");
    };
    assert!(
        url.as_str()
            .starts_with("https://sales.example.org/.openseat/callback?code="),
        "{}",
        url.as_str()
    );
    let query = url.as_str().split_once('?').unwrap().1;
    let code = AuthCode::new(
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix("code="))
            .unwrap(),
    );
    // The root of the content host does not take a code of a domain.
    let err = hub
        .auth
        .finish_host_session(&code, &start.state)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);

    // At the domain, a fresh code makes a session for that address alone.
    let start = hub
        .auth
        .begin_content_session(at_domain, &ReturnPath::new("/report").unwrap());
    let outcome = hub
        .auth
        .authorize(Some(&signed_in.value), space.id, &start.state)
        .await
        .unwrap();
    let Authorized::Redirect(url) = outcome else {
        panic!("{outcome:?}");
    };
    let query = url.as_str().split_once('?').unwrap().1;
    let code = AuthCode::new(
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix("code="))
            .unwrap(),
    );
    let grant = hub
        .auth
        .finish_content_session(at_domain, &code, &start.state)
        .await
        .unwrap();
    assert_eq!(grant.return_path.as_str(), "/report");
    let viewer = hub.auth.cache().session(&grant.session).await.unwrap();
    match viewer.credential {
        Credential::ContentSession { scope, .. } => {
            assert_eq!(scope, SessionScope::Address(at_domain));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        hub.auth
            .cache()
            .may_open(Visitor::Viewer(&viewer), at_domain)
            .await,
        AccessDecision::Allow
    );
    // Not at the space's address on the content host.
    assert_eq!(
        hub.auth
            .cache()
            .may_open(Visitor::Viewer(&viewer), hub.at(&space).await)
            .await,
        AccessDecision::Deny
    );
}

// ------------------------------------------- tokens of Connect's form ----

/// A configuration with the Connect extension on.
fn with_connect() -> crate::AuthConfig {
    let mut config = config();
    config.connect_tokens = true;
    config
}

/// The principal of a token from `openseat login`, just signed in.
async fn logged_in(hub: &Hub, name: &str) -> crate::Principal {
    let request = TokenRequest {
        username: name.to_owned(),
        password: PASSWORD.to_owned(),
        label: "laptop".to_owned(),
        admin: false,
        provider: None,
    };
    let token = hub
        .auth
        .exchange_password(&request, addr(A))
        .await
        .unwrap()
        .token;
    hub.auth.authenticate_bearer(&token, None).await.unwrap()
}

fn connect_new(scopes: Vec<TokenScope>, expires_at: Option<i64>) -> NewToken {
    NewToken {
        label: "rstudio".into(),
        scopes: entries(scopes),
        expires_at,
        user: None,
    }
}

fn recent(p: &crate::Principal, now: i64) -> openseat_types::Result<()> {
    p.require_recent_sign_in(now)
}

#[tokio::test]
async fn a_connect_token_is_made_by_a_recent_sign_in_with_the_form_s_scopes() {
    use openseat_types::api::tokens::{TokenForm, is_connect_token_shape};
    let hub = hub_with(with_connect()).await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let fresh = logged_in(&hub, "alice").await;

    let issued = hub
        .auth
        .create_connect_token(&fresh, connect_new(vec![], None), recent)
        .await
        .unwrap();
    assert!(is_connect_token_shape(&issued.value), "{}", issued.value);
    assert_eq!(issued.token.form, TokenForm::Connect);
    assert_eq!(issued.scopes, [TokenScope::DEPLOY.into()]);
    assert_eq!(issued.token.expires_at, hub.now() + 90 * DAY);
    assert_eq!(issued.token.user_id, alice.id);
    // Only the hash is stored, and the event names the form, not the value.
    let stored = hub.store.token(issued.token.id).await.unwrap().unwrap();
    assert_eq!(stored.hash, openseat_secrets::token_hash(&issued.value));
    assert_eq!(
        hub.events.details("token.created").last().unwrap()["form"],
        "connect"
    );
    assert!(!hub.events.text().contains(&issued.value));

    // With a space: `read` and `deploy:<space>`, stored so.
    let space: openseat_types::id::SpaceName = "sales".parse().unwrap();
    let limited = vec![
        TokenScope::Deploy {
            space: Some(space.clone()),
        },
        TokenScope::Read,
    ];
    let issued = hub
        .auth
        .create_connect_token(&fresh, connect_new(limited, None), recent)
        .await
        .unwrap();
    assert_eq!(
        hub.store
            .token(issued.token.id)
            .await
            .unwrap()
            .unwrap()
            .scopes,
        ["read", "deploy:sales"]
    );

    // Refused shapes of scope: 400.
    for scopes in [
        vec![TokenScope::Deploy { space: Some(space) }],
        vec![TokenScope::Read],
        vec![TokenScope::RUN],
        vec![TokenScope::DEPLOY, TokenScope::Admin],
        vec![TokenScope::DEPLOY, TokenScope::Read],
    ] {
        let err = hub
            .auth
            .create_connect_token(&fresh, connect_new(scopes.clone(), None), recent)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::RequestInvalid, "{scopes:?}");
    }
    // Beyond the maximum: 400. At it: created.
    let err = hub
        .auth
        .create_connect_token(
            &fresh,
            connect_new(vec![], Some(hub.now() + 366 * DAY)),
            recent,
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RequestInvalid);
    assert!(
        err.message.contains("token_max_lifetime"),
        "{}",
        err.message
    );
    hub.auth
        .create_connect_token(
            &fresh,
            connect_new(vec![], Some(hub.now() + 365 * DAY)),
            recent,
        )
        .await
        .unwrap();

    // A sign-in more than 15 minutes old: 403.
    hub.clock.advance(16 * MINUTE);
    let err = hub
        .auth
        .create_connect_token(&fresh, connect_new(vec![], None), recent)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthRecentSigninRequired);
    // A token made with `tokens create` never counts.
    let made = hub
        .auth
        .create_token(
            &logged_in(&hub, "alice").await,
            NewToken {
                label: "ci".into(),
                scopes: entries(vec![TokenScope::DEPLOY]),
                expires_at: None,
                user: None,
            },
        )
        .await
        .unwrap();
    let made = hub
        .auth
        .authenticate_bearer(&made.value, None)
        .await
        .unwrap();
    let err = hub
        .auth
        .create_connect_token(&made, connect_new(vec![], None), recent)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthRecentSigninRequired);
}

#[tokio::test]
async fn without_the_extension_no_connect_token_is_made_or_taken() {
    let on = hub_with(with_connect()).await;
    on.user("alice", ServerRole::Publisher).await;
    let fresh = logged_in(&on, "alice").await;
    let issued = on
        .auth
        .create_connect_token(&fresh, connect_new(vec![], None), recent)
        .await
        .unwrap();

    let off = hub().await;
    off.user("alice", ServerRole::Publisher).await;
    let fresh = logged_in(&off, "alice").await;
    let err = off
        .auth
        .create_connect_token(&fresh, connect_new(vec![], None), recent)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ConnectDisabled);
    // A stored Connect token of a Hub whose extension was switched off is
    // not looked up.
    let mut stored = on.store.token(issued.token.id).await.unwrap().unwrap();
    stored.user_id = fresh.user.id;
    off.store.insert_token(&stored).await.unwrap();
    let err = off
        .auth
        .authenticate_key(&issued.value, true, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
}

#[tokio::test]
async fn a_connect_token_works_only_where_the_extension_takes_it() {
    let hub = hub_with(with_connect()).await;
    hub.user("alice", ServerRole::Publisher).await;
    let fresh = logged_in(&hub, "alice").await;
    let issued = hub
        .auth
        .create_connect_token(&fresh, connect_new(vec![], None), recent)
        .await
        .unwrap();
    let before = hub.store.token(issued.token.id).await.unwrap().unwrap();

    // Not as a bearer token of the API, nor at a space, nor unmarked.
    let err = hub
        .auth
        .authenticate_bearer(&issued.value, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
    assert!(err.message.contains("Posit Connect"), "{}", err.message);
    assert!(
        hub.auth
            .decider()
            .token(&TokenValue::new(&issued.value))
            .await
            .is_none()
    );
    let err = hub
        .auth
        .authenticate_key(&issued.value, false, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
    // None of these looked it up: its last use is unchanged.
    let after = hub.store.token(issued.token.id).await.unwrap().unwrap();
    assert_eq!(after.last_used_at, before.last_used_at);

    // Marked by the extension it works, with its scopes.
    let p = hub
        .auth
        .authenticate_key(&issued.value, true, Some(addr(B)))
        .await
        .unwrap();
    assert_eq!(p.token, Some(issued.token.id));
    assert_eq!(p.source_addr, Some(addr(B)));
    assert!(p.allows(Needed::Read, None));
    assert!(!p.allows(Needed::Run, None));
    // A Hub token is taken by the extension too.
    let hub_token = hub
        .auth
        .create_token(
            &fresh,
            NewToken {
                label: "ci".into(),
                scopes: entries(vec![TokenScope::Read]),
                expires_at: None,
                user: None,
            },
        )
        .await
        .unwrap();
    hub.auth
        .authenticate_key(&hub_token.value, false, None)
        .await
        .unwrap();
    // A wrong value of the right shape, and one of no shape, are refused alike.
    for wrong in ["A".repeat(32), "ost_nothing".to_owned(), String::new()] {
        let err = hub
            .auth
            .authenticate_key(&wrong, true, None)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
    }
    // A Hub token's hash presented as the other form is not found: the
    // form is checked against the stored one.
    let cache = hub.auth.cache();
    assert_eq!(
        cache
            .token_lookup_of(&issued.value, openseat_types::api::tokens::TokenForm::Hub)
            .await,
        TokenLookup::Unknown
    );

    // Revoked, it stops working at once on this node.
    hub.auth
        .revoke_token(&fresh, issued.token.id)
        .await
        .unwrap();
    assert_eq!(
        hub.events.details("token.revoked").last().unwrap()["form"],
        "connect"
    );
    let err = hub
        .auth
        .authenticate_key(&issued.value, true, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
}

#[tokio::test]
async fn no_new_token_outlives_the_maximum() {
    let mut config = with_connect();
    config.token_max_lifetime = Duration::from_secs(7 * 24 * 3600);
    let hub = hub_with(config).await;
    hub.user("alice", ServerRole::Publisher).await;
    let fresh = logged_in(&hub, "alice").await;
    // `openseat login` gives 30 days, cut to the maximum.
    let login = hub
        .store
        .token(fresh.token.unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(login.expires_at - login.created_at, 7 * DAY);
    let new = |expires_at| NewToken {
        label: "ci".into(),
        scopes: entries(vec![TokenScope::Read]),
        expires_at,
        user: None,
    };
    let err = hub
        .auth
        .create_token(&fresh, new(Some(hub.now() + 8 * DAY)))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RequestInvalid);
    // Without an expiry, the default of 30 days is cut to the maximum.
    let issued = hub.auth.create_token(&fresh, new(None)).await.unwrap();
    assert_eq!(issued.token.expires_at, hub.now() + 7 * DAY);
    // So is the Connect form's default of 90 days.
    let issued = hub
        .auth
        .create_connect_token(&fresh, connect_new(vec![], None), recent)
        .await
        .unwrap();
    assert_eq!(issued.token.expires_at, hub.now() + 7 * DAY);
}

#[tokio::test]
async fn a_session_knows_when_its_person_signed_in() {
    let hub = hub_with(with_connect()).await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let signed_in = hub.sign_in("alice").await;
    assert_eq!(signed_in.session.signed_in_at, Some(hub.now()));
    let p = hub
        .auth
        .authenticate_session(&signed_in.value, None)
        .await
        .unwrap();
    assert_eq!(p.session_signed_in_at, Some(hub.now()));
    p.require_recent_session_sign_in(hub.now()).unwrap();
    // The API's check still refuses every session (B14).
    let err = p.require_recent_sign_in(hub.now()).unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthRecentSigninRequired);

    // Ten minutes on, and after a renewal, it is still the first sign-in.
    hub.clock.advance(10 * MINUTE);
    let p = hub
        .auth
        .authenticate_session(&signed_in.value, None)
        .await
        .unwrap();
    p.require_recent_session_sign_in(hub.now()).unwrap();
    let session = hub
        .store
        .session(signed_in.session.id)
        .await
        .unwrap()
        .unwrap();
    assert!(session.last_seen_at > session.created_at, "renewed");
    assert_eq!(session.signed_in_at, Some(session.created_at));
    let token = hub
        .auth
        .create_connect_token(&p, connect_new(vec![], None), |p, now| {
            p.require_recent_session_sign_in(now)
        })
        .await
        .unwrap();
    assert_eq!(token.token.user_id, alice.id);

    // Twenty minutes after the sign-in: refused.
    hub.clock.advance(10 * MINUTE);
    let p = hub
        .auth
        .authenticate_session(&signed_in.value, None)
        .await
        .unwrap();
    let err = p.require_recent_session_sign_in(hub.now()).unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthRecentSigninRequired);

    // A session from before the upgrade has no sign-in time: refused.
    let mut old = hub
        .store
        .session(signed_in.session.id)
        .await
        .unwrap()
        .unwrap();
    old.id = openseat_types::id::SessionId::new();
    old.value_hash = openseat_secrets::token_hash(&"o".repeat(43));
    old.signed_in_at = None;
    old.last_seen_at = hub.now();
    hub.store.insert_session(&old).await.unwrap();
    let p = hub
        .auth
        .authenticate_session(&"o".repeat(43), None)
        .await
        .unwrap();
    assert_eq!(p.session_signed_in_at, None);
    let err = p.require_recent_session_sign_in(hub.now()).unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthRecentSigninRequired);
    // A token is never a session, however recent its sign-in.
    let fresh = logged_in(&hub, "alice").await;
    let err = fresh.require_recent_session_sign_in(hub.now()).unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthRecentSigninRequired);
}

#[tokio::test]
async fn a_connect_key_is_known_while_stored_and_after_it_is_revoked() {
    let hub = hub_with(with_connect()).await;
    hub.user("alice", ServerRole::Publisher).await;
    let fresh = logged_in(&hub, "alice").await;
    let issued = hub
        .auth
        .create_connect_token(&fresh, connect_new(vec![], None), recent)
        .await
        .unwrap();
    let decider = hub.auth.decider();
    assert_eq!(decider.connect_key_known(&issued.value).await, Some(true));
    // Of the shape, but never issued; and not of the shape at all.
    assert_eq!(
        decider
            .connect_key_known("aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09")
            .await,
        Some(false)
    );
    assert_eq!(decider.connect_key_known("ost_abc").await, Some(false));
    hub.auth
        .revoke_token(&fresh, issued.token.id)
        .await
        .unwrap();
    assert_eq!(decider.connect_key_known(&issued.value).await, Some(true));
}

#[tokio::test]
async fn a_session_makes_a_token_only_within_five_minutes_of_its_sign_in_and_a_token_is_not_asked()
{
    let hub = hub().await;
    let user = hub.user("alice", ServerRole::Admin).await;
    let session = hub.principal(&user).await;
    let new = |scope| NewToken {
        label: "ci".into(),
        scopes: entries(vec![scope]),
        expires_at: None,
        user: None,
    };
    hub.clock.advance(5 * MINUTE);
    hub.auth
        .create_token(&session, new(TokenScope::Admin))
        .await
        .unwrap();
    hub.clock.advance(1);
    for scope in [TokenScope::Read, TokenScope::DEPLOY, TokenScope::Admin] {
        let err = hub
            .auth
            .create_token(&session, new(scope))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthRecentSigninRequired);
    }
    // A caller that is a token has no session to be old.
    let by_token = logged_in(&hub, "alice").await;
    hub.auth
        .create_token(&by_token, new(TokenScope::Read))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_page_proof_is_the_password_typed_again_and_is_for_one_user() {
    use crate::pam::Transport;
    use crate::proof::FreshWay;
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let bob = hub.user("bob", ServerRole::Publisher).await;
    let alice_session = hub.principal(&alice).await;
    let bob_session = hub.principal(&bob).await;
    assert_eq!(
        hub.auth.fresh_way(&alice).await.unwrap(),
        FreshWay::Password
    );
    // A session an hour old, with the password typed again.
    hub.clock.advance(HOUR);
    for typed in [None, Some(""), Some("a wrong password")] {
        let err = hub
            .auth
            .prove_fresh(&alice_session, typed, addr(A), Transport::Plain)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthInvalidCredentials, "{typed:?}");
    }
    // One proof makes one token: it is taken by value, so each call below
    // has a proof of its own.
    let prove = || {
        hub.auth
            .prove_fresh(&alice_session, Some(PASSWORD), addr(A), Transport::Plain)
    };
    let new = || NewToken {
        label: "ci".into(),
        scopes: entries(vec![TokenScope::Read]),
        expires_at: None,
        user: None,
    };
    hub.auth
        .create_token_proved(&alice_session, new(), prove().await.unwrap())
        .await
        .unwrap();
    // Alice's proof is not Bob's, and no proof makes a token for another
    // user.
    let err = hub
        .auth
        .create_token_proved(&bob_session, new(), prove().await.unwrap())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);
    let for_bob = NewToken {
        user: Some(bob.id),
        ..new()
    };
    let err = hub
        .auth
        .create_token_proved(&alice_session, for_bob, prove().await.unwrap())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);

    // An account with no password and no provider cannot prove it.
    let mut stored = hub.store.user(bob.id).await.unwrap().unwrap();
    stored.password_hash = None;
    hub.store.update_user(&stored).await.unwrap();
    let mut bob_session = bob_session;
    bob_session.user = stored.clone();
    assert_eq!(hub.auth.fresh_way(&stored).await.unwrap(), FreshWay::Cannot);
    let err = hub
        .auth
        .prove_fresh(&bob_session, Some(PASSWORD), addr(A), Transport::Plain)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthRecentSigninRequired);
    assert!(err.message.contains("openseat login"), "{}", err.message);
    // A token is no session: it proves nothing on a page.
    let by_token = logged_in(&hub, "alice").await;
    let err = hub
        .auth
        .prove_fresh(&by_token, Some(PASSWORD), addr(A), Transport::Plain)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);
}

#[tokio::test]
async fn signing_out_the_other_sessions_keeps_the_session_and_the_tokens() {
    let hub = hub().await;
    let user = hub.user("alice", ServerRole::Publisher).await;
    let here = hub.principal(&user).await;
    let there = hub.sign_in("alice").await;
    let token = logged_in(&hub, "alice").await;
    hub.auth.sign_out_other_sessions(&here).await.unwrap();
    hub.auth
        .authenticate_session(&hub.sign_in("alice").await.value, None)
        .await
        .unwrap();
    assert!(
        hub.auth
            .authenticate_session(&there.value, None)
            .await
            .is_err()
    );
    assert!(
        hub.store
            .session(here.session.unwrap())
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        hub.store
            .token(token.token.unwrap())
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(hub.events.count("sign_out.others"), 1);
    let err = hub.auth.sign_out_other_sessions(&token).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);
}

#[tokio::test]
async fn approving_a_sign_in_needs_the_password_or_a_session_of_five_minutes() {
    use crate::device::{AdminGrant, DeviceDecision};
    use openseat_types::api::device::DeviceRequest;
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let session = hub.principal(&alice).await;
    let request = DeviceRequest {
        label: "laptop".into(),
        scopes: None,
        fresh: false,
    };
    let view = |actor: &crate::Principal| {
        let hub = &hub;
        let request = request.clone();
        let actor = actor.clone();
        async move {
            let started = hub.auth.device_start(&request, addr(B)).await.unwrap();
            let view = hub
                .auth
                .device_request(&actor, &started.user_code, addr(A))
                .await
                .unwrap();
            (started, view.admin)
        }
    };
    // Five minutes: nothing more is asked. One millisecond more: the
    // password.
    hub.clock.advance(5 * MINUTE);
    assert_eq!(view(&session).await.1, AdminGrant::SessionRecent);
    hub.clock.advance(1);
    let (started, grant) = view(&session).await;
    assert_eq!(grant, AdminGrant::Password);
    for wrong in [None, Some("not the password")] {
        let err = hub
            .auth
            .device_decide(&session, &started.user_code, true, wrong, addr(A))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthInvalidCredentials, "{wrong:?}");
    }
    let decided = hub
        .auth
        .device_decide(&session, &started.user_code, true, Some(PASSWORD), addr(A))
        .await
        .unwrap();
    assert!(matches!(decided, DeviceDecision::Approved(_)));

    // An old session of an account with no password the Hub may check
    // (here: none): told to sign in again, and no token is made.
    let mut newer = hub.principal(&alice).await;
    let mut stored = hub.store.user(alice.id).await.unwrap().unwrap();
    stored.password_hash = None;
    hub.store.update_user(&stored).await.unwrap();
    let mut old = session.clone();
    old.user = stored.clone();
    let (started, grant) = view(&old).await;
    assert_eq!(grant, AdminGrant::SignInAgain);
    let err = hub
        .auth
        .device_decide(&old, &started.user_code, true, None, addr(A))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthRecentSigninRequired);
    assert!(
        err.message.contains("Sign out and sign in"),
        "{}",
        err.message
    );
    // A session of that account that began just now approves.
    newer.user = stored;
    assert_eq!(view(&newer).await.1, AdminGrant::SessionRecent);
}

#[tokio::test]
async fn an_account_whose_local_password_is_not_allowed_has_no_password_to_prove_with() {
    use crate::proof::FreshWay;
    let mut config = config();
    config.local = openseat_types::config::LocalSignIn::AdminOnly;
    let hub = hub_with(config).await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let admin = hub.user("root", ServerRole::Admin).await;
    assert!(!hub.auth.local_password_usable(&alice));
    assert!(hub.auth.local_password_usable(&admin));
    assert_eq!(hub.auth.fresh_way(&alice).await.unwrap(), FreshWay::Cannot);
    assert_eq!(
        hub.auth.fresh_way(&admin).await.unwrap(),
        FreshWay::Password
    );
    // No failed sign-in is counted for a password that cannot succeed.
    // (Alice cannot sign in with a password here: take the session of the
    // administrator and give it her account.)
    let mut session = hub.principal(&admin).await;
    session.user = alice.clone();
    let err = hub
        .auth
        .prove_fresh(
            &session,
            Some(PASSWORD),
            addr(A),
            crate::pam::Transport::Plain,
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthRecentSigninRequired);
}

// ------------------------------------------------- roles this release
// does not know (AC0) ---

const K1: &str = "galaxy-role";

#[tokio::test]
async fn an_account_with_an_unknown_role_signs_in_and_holds_nothing() {
    use crate::access::{SpaceAccess, server_permissions, space_permissions};
    use openseat_store::testing_roles::{self, KeyAt};
    use openseat_types::permissions::Perm;
    let hub = hub().await;
    let carol = hub.user("carol", ServerRole::Publisher).await;
    let mine = hub.space("mine", &carol, Visibility::Private).await;
    let open = hub.space("open", &carol, Visibility::AllUsers).await;
    let shown = hub.space("shown", &carol, Visibility::Public).await;
    testing_roles::write_key(&hub.store, KeyAt::User(carol.id), K1)
        .await
        .unwrap();

    // Asking for a token with `admin` is refused, as for any account that
    // is not an administrator. Without `admin` a token is made.
    let request = TokenRequest {
        username: "carol".into(),
        password: PASSWORD.into(),
        label: "laptop".into(),
        admin: true,
        provider: None,
    };
    let err = hub
        .auth
        .exchange_password(&request, addr(A))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);
    let plain = TokenRequest {
        admin: false,
        ..request
    };
    hub.auth.exchange_password(&plain, addr(A)).await.unwrap();

    let mut principal = hub.principal(&carol).await;
    assert_eq!(principal.role, ServerRole::Unknown);
    // A credential that carries `admin` changes nothing.
    principal.scopes = Some(vec![TokenScope::Admin.into()]);
    let err = crate::admin::require(&principal, Perm::ServerUsersManage).unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthForbidden);
    let subject = principal.subject();
    assert!(!server_permissions(&subject).contains(Perm::ServerSpacesCreate));
    let no_rules = [];
    for (space, opens) in [(&mine, false), (&open, false), (&shown, true)] {
        let access = SpaceAccess::of(space, &no_rules);
        assert_eq!(
            space_permissions(&subject, &access).contains(Perm::SpaceOpen),
            opens,
            "{}",
            space.name
        );
    }
}

#[tokio::test]
async fn changing_the_password_of_an_account_with_an_unknown_role_keeps_its_key() {
    use openseat_store::testing_roles::{self, KeyAt};
    let hub = hub().await;
    let carol = hub.user("carol", ServerRole::Publisher).await;
    testing_roles::write_key(&hub.store, KeyAt::User(carol.id), K1)
        .await
        .unwrap();
    hub.auth
        .change_password(
            carol.id,
            PASSWORD,
            "another password of the test",
            None,
            addr(A),
        )
        .await
        .unwrap();
    assert_eq!(
        testing_roles::stored_key(&hub.store, KeyAt::User(carol.id))
            .await
            .unwrap()
            .as_deref(),
        Some(K1)
    );
}

#[tokio::test]
async fn a_token_with_a_scope_entry_this_release_does_not_know_is_refused() {
    use openseat_store::testing_roles;
    // AC-43, today's behaviour pinned: a newer release's scope entry makes
    // the token invalid here.
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let alice = hub.principal(&alice).await;
    let issued = hub
        .auth
        .create_token(
            &alice,
            NewToken {
                label: "reader".into(),
                scopes: entries(vec![TokenScope::Read]),
                expires_at: None,
                user: None,
            },
        )
        .await
        .unwrap();
    hub.auth
        .authenticate_bearer(&issued.value, None)
        .await
        .unwrap();
    testing_roles::write_token_scopes(&hub.store, issued.token.id, &["read", "galaxy.open"])
        .await
        .unwrap();
    // The decision of the token may be cached: a new token value is not
    // needed, only a fresh read.
    hub.clock.advance(HOUR);
    let err = hub
        .auth
        .authenticate_bearer(&issued.value, None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AuthInvalidCredentials);
}

#[tokio::test]
async fn set_access_refuses_a_role_this_release_does_not_know_before_it_writes_anything() {
    let hub = hub().await;
    let alice = hub.user("alice", ServerRole::Publisher).await;
    let bob = hub.user("bob", ServerRole::Publisher).await;
    let space = hub.space("sales", &alice, Visibility::Private).await;
    let owner = hub.principal(&alice).await;
    let rules = [
        (RulePrincipal::User(bob.id), SpaceRole::Viewer),
        (RulePrincipal::User(alice.id), SpaceRole::Unknown),
    ];
    let err = hub
        .auth
        .set_access(
            &owner,
            space.id,
            space.revision,
            Visibility::Public,
            &rules,
            &[],
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RoleNotFound);
    // Nothing was written: not the visibility, not the revision, no rule.
    let stored = hub.store.space(space.id).await.unwrap().unwrap();
    assert_eq!(stored.visibility, Visibility::Private);
    assert_eq!(stored.revision, space.revision);
    assert!(
        hub.store
            .list_access_rules(space.id)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_applies_here_at_once_and_on_another_member_within_five_seconds() {
    use crate::permissions::ROLE_POLL;
    use openseat_store::model::RolePerms;
    use openseat_store::repo::RoleRepo;
    use openseat_types::permissions::{Perm, RoleKind};

    let first = hub().await;
    let second = first.second_member().await;
    let watching = tokio::spawn(second.auth.watch_roles(ROLE_POLL));
    for round in 0..10 {
        let adding = round % 2 == 0;
        let mut row = first
            .store
            .role(RoleKind::Space, "viewer")
            .await
            .unwrap()
            .unwrap();
        let RolePerms::Set(set) = row.permissions else {
            panic!("the viewer role holds a set");
        };
        row.permissions = RolePerms::Set(if adding {
            set.with(Perm::SpaceLogsRead)
        } else {
            set.without(Perm::SpaceLogsRead)
        });
        let written = first.store.update_role(&row).await.unwrap();
        first
            .auth
            .roles_changed(written.access_revision)
            .await
            .unwrap();
        let held = |h: &Hub| {
            h.auth
                .roles()
                .unwrap()
                .space("viewer")
                .unwrap()
                .perms
                .contains(Perm::SpaceLogsRead)
        };
        assert_eq!(held(&first), adding, "round {round}: here, at once");
        let mut waited = 0;
        while held(&second) != adding {
            assert!(
                waited < 50,
                "round {round}: the other member did not follow"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
            waited += 1;
        }
    }
    watching.abort();
}

/// A source of roles that never answers, for the staleness of the snapshot.
pub(crate) struct DownRoles;

impl crate::permissions::RoleSource for DownRoles {
    fn access_revision(
        &self,
    ) -> crate::permissions::BoxFuture<'_, openseat_store::repo::StoreResult<i64>> {
        Box::pin(async {
            Err(openseat_store::repo::StoreError::Unavailable(
                "down".to_owned(),
            ))
        })
    }

    fn roles(
        &self,
    ) -> crate::permissions::BoxFuture<
        '_,
        openseat_store::repo::StoreResult<(
            Vec<openseat_store::model::RoleRow>,
            Vec<(openseat_types::id::GroupId, String)>,
        )>,
    > {
        Box::pin(async {
            Err(openseat_store::repo::StoreError::Unavailable(
                "down".to_owned(),
            ))
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_groups_server_role_reaches_its_members_and_leaves_with_them() {
    use openseat_store::repo::{GroupRepo, RoleRepo};
    use openseat_types::permissions::Perm;

    let hub = hub().await;
    let vwr = hub.user("vwr", ServerRole::Viewer).await;
    let publishers = hub.group("publishers", &[&vwr]).await;
    let written = hub
        .store
        .set_group_server_role(
            publishers.id,
            publishers.revision,
            Some(("publisher", 1)),
            hub.now(),
        )
        .await
        .unwrap();
    hub.auth
        .roles_changed(written.access_revision)
        .await
        .unwrap();
    let held = hub.principal(&vwr).await;
    assert!(crate::access::server_permissions(&held.subject()).contains(Perm::ServerSpacesCreate));

    hub.store
        .remove_group_member(publishers.id, vwr.id)
        .await
        .unwrap();
    hub.auth.cache().invalidate_groups();
    let left = hub.principal(&vwr).await;
    assert!(!crate::access::server_permissions(&left.subject()).contains(Perm::ServerSpacesCreate));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_proxy_opens_a_private_space_by_an_every_space_role() {
    use crate::permissions::tests::{K3, row};
    use openseat_store::repo::RoleRepo;
    use openseat_types::permissions::{PermSet, RoleKind};

    let hub = hub().await;
    let owner = hub.user("pub-owner", ServerRole::Publisher).await;
    let vwr = hub.user("vwr", ServerRole::Viewer).await;
    let sales = hub.space("sales", &owner, Visibility::Private).await;
    let public = hub.space("open", &owner, Visibility::Public).await;
    let signed_in = hub.sign_in("vwr").await;
    // A content session is issued for one address, and only to an account
    // that may open it: the rule that lets `vwr` in is taken off again.
    hub.grant(&sales, RulePrincipal::User(vwr.id), SpaceRole::Viewer)
        .await;
    let session = hub.content_session(&signed_in, &sales).await;
    let public_session = hub.content_session(&signed_in, &public).await;
    hub.store
        .delete_access_rule(sales.id, RulePrincipal::User(vwr.id))
        .await
        .unwrap();
    let cache = hub.auth.cache();
    cache.invalidate(sales.id);
    let viewer = cache.session(&session).await.unwrap();
    let public_viewer = cache.session(&public_session).await.unwrap();
    let at_sales = hub.at(&sales).await;
    let at_public = hub.at(&public).await;

    let auditor = row(
        RoleKind::Server,
        K3,
        "auditor",
        PermSet::EMPTY,
        Some("viewer"),
        Some("viewer"),
    );
    let written = hub.store.insert_role(&auditor).await.unwrap();
    let auditors = hub.group("auditors", &[&vwr]).await;
    // Without the role the group holds, a private space stays shut.
    hub.auth
        .roles_changed(written.access_revision)
        .await
        .unwrap();
    assert_eq!(
        cache.may_open(Visitor::Viewer(&viewer), at_sales).await,
        AccessDecision::Deny
    );
    let written = hub
        .store
        .set_group_server_role(
            auditors.id,
            auditors.revision,
            Some((K3, written.revision)),
            hub.now(),
        )
        .await
        .unwrap();
    hub.auth
        .roles_changed(written.access_revision)
        .await
        .unwrap();
    assert_eq!(
        cache.may_open(Visitor::Viewer(&viewer), at_sales).await,
        AccessDecision::Allow
    );

    // The roles cannot be read for longer than `access.max_stale`: what
    // needs authorisation is unavailable, and a public space is served.
    assert!(!hub.auth.inner.roles.poll(&DownRoles, hub.now()).await);
    hub.clock.advance(MAX_STALE + 1);
    assert!(!hub.auth.inner.roles.poll(&DownRoles, hub.now()).await);
    assert_eq!(
        cache.may_open(Visitor::Viewer(&viewer), at_sales).await,
        AccessDecision::Unavailable
    );
    assert_eq!(
        cache
            .may_open(Visitor::Viewer(&public_viewer), at_public)
            .await,
        AccessDecision::Allow
    );
    assert_eq!(
        hub.auth.roles().unwrap_err().code,
        ErrorCode::StorageDatabaseUnavailable
    );
}

// ------------------------------------------ the entries of a new token ----

/// Three spaces of `pub-owner`, the custom roles of the plan, and `mgr`,
/// who holds `account-manager` through a group.
struct Scoped {
    hub: Hub,
    adm: User,
    vwr: User,
    owner: User,
    plain: User,
    mgr: User,
    mgr_group: openseat_types::id::GroupId,
    sales: openseat_store::model::Space,
    log_reader: String,
}

async fn scoped() -> Scoped {
    let hub = hub().await;
    let adm = hub.user("adm", ServerRole::Admin).await;
    let vwr = hub.user("vwr", ServerRole::Viewer).await;
    let owner = hub.user("pub-owner", ServerRole::Publisher).await;
    let plain = hub.user("pub-plain", ServerRole::Publisher).await;
    let mgr = hub.user("mgr", ServerRole::Viewer).await;
    let sales = hub.space("sales", &owner, Visibility::Private).await;
    hub.space("other", &owner, Visibility::Private).await;
    let admin = hub.principal(&adm).await;
    let role = |kind, name: &str, perms: &[&str], reach: Option<&str>| crate::NewRole {
        kind,
        name: name.to_owned(),
        description: String::new(),
        permissions: perms.iter().map(|p| (*p).to_owned()).collect(),
        reach: reach.map(str::to_owned),
        every_space: None,
    };
    use openseat_types::permissions::RoleKind;
    let log_reader = hub
        .auth
        .create_role(
            &admin,
            role(
                RoleKind::Space,
                "log-reader",
                &["space.open", "space.logs.read", "space.deployments.read"],
                None,
            ),
        )
        .await
        .unwrap()
        .key;
    hub.auth
        .create_role(
            &admin,
            role(
                RoleKind::Server,
                "account-manager",
                &[
                    "server.spaces.create",
                    "server.users.read",
                    "server.users.manage",
                ],
                Some("*"),
            ),
        )
        .await
        .unwrap();
    // A principal holds the roles of the moment it was made.
    let admin = hub.principal(&adm).await;
    let mgr_group = hub
        .auth
        .create_group_with_role(&admin, "managers", &[mgr.id], Some("account-manager"))
        .await
        .unwrap()
        .id;
    Scoped {
        hub,
        adm,
        vwr,
        owner,
        plain,
        mgr,
        mgr_group,
        sales,
        log_reader,
    }
}

/// A new token that asks for `texts`, for the actor or for `user`.
fn asks(texts: &[&str], user: Option<&User>) -> NewToken {
    NewToken {
        label: "ci".into(),
        scopes: texts
            .iter()
            .map(|t| ScopeEntry::parse_asked(t).unwrap())
            .collect(),
        expires_at: None,
        user: user.map(|u| u.id),
    }
}

impl Scoped {
    async fn make(
        &self,
        actor: &crate::Principal,
        texts: &[&str],
    ) -> openseat_types::Result<crate::token::IssuedToken> {
        self.hub.auth.create_token(actor, asks(texts, None)).await
    }

    /// As [`Scoped::make`], by a sign-in session of `user`.
    async fn made_by(
        &self,
        user: &User,
        texts: &[&str],
    ) -> openseat_types::Result<crate::token::IssuedToken> {
        self.make(&self.hub.principal(user).await, texts).await
    }

    async fn credential(&self, user: &User, texts: &[&str]) -> crate::Principal {
        let issued = self.made_by(user, texts).await.unwrap();
        self.hub
            .auth
            .authenticate_bearer(&issued.value, None)
            .await
            .unwrap()
    }

    async fn tokens(&self) -> usize {
        self.hub.store.list_tokens(None).await.unwrap().len()
    }
}

#[tokio::test]
async fn an_entry_is_made_only_by_who_holds_it() {
    let s = scoped().await;
    let refused = |e: openseat_types::Error| {
        assert_eq!(e.code, ErrorCode::TokenScopeNotHeld, "{e}");
        e.message
    };
    let message = refused(
        s.made_by(&s.vwr, &["space.deploy:sales"])
            .await
            .unwrap_err(),
    );
    assert!(
        message.contains("`space.deploy:sales`") && message.contains("`space.deploy`"),
        "{message}"
    );
    assert_eq!(s.tokens().await, 0);

    // A collaborator holds it; it stays listed when the rule goes.
    let rule = RulePrincipal::User(s.plain.id);
    s.hub.grant(&s.sales, rule, SpaceRole::Collaborator).await;
    let issued = s.made_by(&s.plain, &["space.deploy:sales"]).await.unwrap();
    let message = refused(
        s.made_by(&s.plain, &["space-role:owner:sales"])
            .await
            .unwrap_err(),
    );
    assert!(message.contains("space.access.manage"), "{message}");
    s.hub
        .store
        .delete_access_rule(s.sales.id, rule)
        .await
        .unwrap();
    s.hub.auth.cache().invalidate(s.sales.id);
    let decider = s.hub.auth.decider();
    let open = |value: String| {
        let decider = decider.clone();
        let hub = &s.hub;
        let sales = s.sales.clone();
        async move {
            let viewer = decider.token(&TokenValue::new(&value)).await.unwrap();
            decider
                .may_open(Visitor::Viewer(&viewer), hub.at(&sales).await)
                .await
        }
    };
    assert_eq!(open(issued.value.clone()).await, AccessDecision::Deny);
    assert!(s.hub.store.token(issued.token.id).await.unwrap().is_some());
    s.hub.grant(&s.sales, rule, SpaceRole::Collaborator).await;
    s.hub.auth.cache().invalidate(s.sales.id);
    assert_eq!(open(issued.value.clone()).await, AccessDecision::Allow);

    // With no space named: held in at least one space.
    s.made_by(&s.owner, &["space.secrets.edit"]).await.unwrap();
    refused(
        s.made_by(&s.vwr, &["space.secrets.edit"])
            .await
            .unwrap_err(),
    );
    // Server and account permissions, server-wide.
    s.made_by(&s.mgr, &["server.users.read"]).await.unwrap();
    s.made_by(&s.mgr, &["server-role:account-manager"])
        .await
        .unwrap();
    let message = refused(
        s.made_by(&s.plain, &["server.users.read"])
            .await
            .unwrap_err(),
    );
    assert!(message.contains("`server.users.read`"), "{message}");
    s.made_by(&s.vwr, &["account.tokens"]).await.unwrap();
}

#[tokio::test]
async fn the_refusal_is_the_same_for_a_hidden_and_a_missing_space() {
    let s = scoped().await;
    let hidden = s.made_by(&s.vwr, &["space.open:other"]).await.unwrap_err();
    let missing = s
        .made_by(&s.vwr, &["space.open:nothere"])
        .await
        .unwrap_err();
    assert_eq!(hidden.code, ErrorCode::TokenScopeNotHeld);
    assert_eq!(missing.code, hidden.code);
    assert_eq!(missing.code.http_status(), hidden.code.http_status());
    assert_eq!(missing.message.replace("nothere", "other"), hidden.message);
}

#[tokio::test]
async fn a_token_makes_only_what_its_scope_covers() {
    let s = scoped().await;
    let code =
        |r: openseat_types::Result<crate::token::IssuedToken>| r.map(|_| ()).map_err(|e| e.code);
    let not_held = Err(ErrorCode::TokenScopeNotHeld);
    let forbidden = Err(ErrorCode::AuthForbidden);
    s.hub.space("a", &s.owner, Visibility::Private).await;
    s.hub.space("b", &s.owner, Visibility::Private).await;

    // Without `account.tokens` the API manages no token (checked by the
    // route); what it could not give, it does not give here either.
    let run = s.credential(&s.owner, &["run:a"]).await;
    assert!(!run.may_manage_tokens());

    let read = s.credential(&s.owner, &["read"]).await;
    assert_eq!(code(s.make(&read, &["space.deploy:a"]).await), not_held);
    assert_eq!(code(s.make(&read, &["space.logs.read:a"]).await), Ok(()));
    assert_eq!(code(s.make(&read, &["deploy:a"]).await), forbidden);

    let narrow = s
        .credential(&s.owner, &["account.tokens", "space.deploy:a"])
        .await;
    assert_eq!(code(s.make(&narrow, &["space.deploy:a"]).await), Ok(()));
    assert_eq!(code(s.make(&narrow, &["space.deploy:b"]).await), not_held);
    assert_eq!(code(s.make(&narrow, &["space.deploy"]).await), not_held);
    let refused = s.make(&narrow, &["space.deploy:b"]).await.unwrap_err();
    assert!(
        refused.message.contains("the token you are using")
            && refused.message.contains("openseat login"),
        "{refused}"
    );

    // The words `read` and `deploy` give permissions of galaxies too (GX-55),
    // and no other entry does: entries for all the rest of a word do not
    // make it. `deploy` gives what `read` gives too, so it makes `read`.
    let reads = [
        "account.read",
        "account.tokens",
        "space.open",
        "space.runs.read",
        "space.logs.read",
        "space.deployments.read",
        "space.settings.read",
        "space.outputs.read",
        "space.access.read",
    ];
    let changes = [
        "read",
        "account.edit",
        "server.spaces.create",
        "space.deploy",
        "space.deploy_binary",
        "space.settings.edit",
        "space.schedule.edit",
        "space.secrets.edit",
        "space.access.manage",
        "space.addresses.manage",
        "space.notifications.manage",
        "space.delete",
    ];
    let reads = s.credential(&s.owner, &reads).await;
    assert_eq!(code(s.make(&reads, &["read"]).await), forbidden);
    let changes = s.credential(&s.owner, &changes).await;
    assert_eq!(code(s.make(&changes, &["deploy"]).await), forbidden);
    assert_eq!(code(s.make(&changes, &["read"]).await), Ok(()));
    let deploy = s.credential(&s.owner, &["deploy"]).await;
    assert_eq!(code(s.make(&deploy, &["read"]).await), Ok(()));

    // Every server permission and every space is still not `admin`.
    let role = s
        .credential(&s.adm, &["account.tokens", "server-role:admin"])
        .await;
    assert_eq!(code(s.make(&role, &["admin"]).await), forbidden);
    for text in ["admin", "space.deploy:b", "space.deploy"] {
        assert_eq!(code(s.made_by(&s.adm, &[text]).await), Ok(()), "{text}");
    }
    for text in ["space.deploy:a", "space.deploy:b", "space.deploy"] {
        assert_eq!(code(s.made_by(&s.owner, &[text]).await), Ok(()), "{text}");
    }

    let both = s
        .credential(&s.owner, &["read", "space-role:log-reader:sales"])
        .await;
    assert_eq!(
        code(s.make(&both, &["space-role:log-reader:sales"]).await),
        Ok(())
    );
    assert_eq!(
        code(s.make(&both, &["space-role:log-reader"]).await),
        Ok(())
    );
}

#[tokio::test]
async fn a_token_for_another_account_is_checked_against_that_account() {
    let s = scoped().await;
    let adm = s.hub.principal(&s.adm).await;
    let for_vwr = asks(&["space.deploy:sales"], Some(&s.vwr));
    let e = s.hub.auth.create_token(&adm, for_vwr).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::TokenScopeNotHeld, "{e}");
    assert!(e.message.contains("`vwr`"), "{e}");
    s.hub
        .grant(
            &s.sales,
            RulePrincipal::User(s.plain.id),
            SpaceRole::Collaborator,
        )
        .await;
    let for_plain = asks(&["space.deploy:sales"], Some(&s.plain));
    let issued = s.hub.auth.create_token(&adm, for_plain).await.unwrap();
    assert_eq!(issued.token.user_id, s.plain.id);
}

#[tokio::test]
async fn the_limits_of_a_scope() {
    let s = scoped().await;
    let adm = s.hub.principal(&s.adm).await;
    let spaces: Vec<String> = (0..33).map(|i| format!("space.open:s{i:02}")).collect();
    let texts: Vec<&str> = spaces.iter().map(String::as_str).collect();
    s.make(&adm, &texts[..32]).await.unwrap();
    let mut with_two_the_same = texts[..32].to_vec();
    with_two_the_same.push(texts[0]);
    let issued = s.make(&adm, &with_two_the_same).await.unwrap();
    assert_eq!(issued.token.scopes.len(), 32);
    let before = s.tokens().await;
    let e = s.make(&adm, &texts).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::TokenScopeTooMany, "{e}");

    // By its name and by the word of a seeded role: one entry.
    let owner = s.hub.principal(&s.owner).await;
    let one = s
        .make(&owner, &["space-role:viewer", "space-role:viewer"])
        .await
        .unwrap();
    assert_eq!(one.token.scopes, ["space-role:viewer"]);

    let long = format!("space.open:{}", "a".repeat(118));
    assert_eq!(long.len(), 129);
    for bad in ["space.nope", long.as_str()] {
        let e = crate::token::parse_asked_scopes(&[bad.to_owned()]).unwrap_err();
        assert_eq!(e.code, ErrorCode::TokenScopeInvalid, "{e}");
    }
    let e = s.make(&owner, &["space-role:nope"]).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::RoleNotFound, "{e}");
    let e = s.make(&adm, &["server-role:viewer"]).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::TokenScopeInvalid, "{e}");
    assert_eq!(s.tokens().await, before + 1);
}

#[tokio::test]
async fn a_role_is_stored_by_key_and_words_as_before() {
    let s = scoped().await;
    let issued = s
        .made_by(&s.owner, &["space-role:log-reader:sales"])
        .await
        .unwrap();
    let stored = s.hub.store.token(issued.token.id).await.unwrap().unwrap();
    assert_eq!(
        stored.scopes,
        [format!("space-role:{}:sales", s.log_reader)]
    );
    let words = s.made_by(&s.owner, &["run", "read"]).await.unwrap();
    assert_eq!(words.token.scopes, ["read", "run"]);
}

#[tokio::test]
async fn admin_may_be_asked_by_who_holds_a_server_permission() {
    use crate::device::DeviceDecision;
    use openseat_types::api::device::DeviceRequest;
    let s = scoped().await;
    let request = TokenRequest {
        username: "mgr".into(),
        password: PASSWORD.into(),
        label: "laptop".into(),
        admin: true,
        provider: None,
    };
    let device = DeviceRequest {
        label: "laptop".into(),
        scopes: Some(vec![TokenScope::Read, TokenScope::Admin]),
        fresh: false,
    };
    let mgr = s.hub.principal(&s.mgr).await;

    let made = s.made_by(&s.mgr, &["admin"]).await.unwrap();
    let signed_in = s
        .hub
        .auth
        .exchange_password(&request, addr(A))
        .await
        .unwrap();
    let approved = device_token_of(&s.hub, &mgr, &device, Some(PASSWORD))
        .await
        .unwrap();
    for value in [&made.value, &signed_in.token] {
        let p = s.hub.auth.authenticate_bearer(value, None).await.unwrap();
        assert!(p.grant().is_all());
        assert!(crate::admin::require(&p, Perm::ServerUsersRead).is_ok());
        assert!(crate::admin::require(&p, Perm::ServerStatusRead).is_err());
    }
    assert!(approved.grant().is_all());

    // `pub-plain` holds no server permission but `server.spaces.create`.
    let plain = s.hub.principal(&s.plain).await;
    let e = s.made_by(&s.plain, &["admin"]).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthForbidden);
    assert!(e.message.contains("hold a server permission"), "{e}");
    let request_plain = TokenRequest {
        username: "pub-plain".into(),
        ..request.clone()
    };
    let e = s
        .hub
        .auth
        .exchange_password(&request_plain, addr(A))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthForbidden);
    let e = device_token_of(&s.hub, &plain, &device, Some(PASSWORD))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthForbidden);

    // The role goes between the approval and the poll: no `admin`.
    let started = s.hub.auth.device_start(&device, addr(B)).await.unwrap();
    let decision = s
        .hub
        .auth
        .device_decide(&mgr, &started.user_code, true, Some(PASSWORD), addr(A))
        .await
        .unwrap();
    assert!(matches!(decision, DeviceDecision::Approved(_)));
    s.hub
        .store
        .remove_group_member(s.mgr_group, s.mgr.id)
        .await
        .unwrap();
    s.hub.auth.cache().invalidate_groups();
    let token = s
        .hub
        .auth
        .device_poll(&started.device_code, addr(B))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(token.scopes, [TokenScope::Read]);
}

#[tokio::test]
async fn a_token_is_made_under_the_roles_as_they_are_now() {
    let s = scoped().await;
    // The maker was authenticated before its role lost a permission.
    let maker = s
        .credential(&s.owner, &["space-role:log-reader:sales"])
        .await;
    let admin = s.hub.principal(&s.adm).await;
    let narrowed = crate::roles::RoleChange {
        name: None,
        description: None,
        permissions: Some(vec!["space.open".to_owned()]),
        reach: None,
        every_space: None,
    };
    s.hub
        .auth
        .update_role(
            &admin,
            openseat_types::permissions::RoleKind::Space,
            "log-reader",
            1,
            narrowed,
        )
        .await
        .unwrap();
    for asked in ["space.logs.read:sales", "space-role:owner:sales"] {
        let e = s.make(&maker, &[asked]).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::TokenScopeNotHeld, "{asked}: {e}");
    }
    s.make(&maker, &["space.open:sales"]).await.unwrap();
}

#[tokio::test]
async fn a_shown_token_says_what_it_gives_after_its_owner_changed() {
    use openseat_store::repo::UserRepo;
    let s = scoped().await;
    let boss = s.hub.user("boss", ServerRole::Admin).await;
    let made = s
        .made_by(&boss, &["admin", "space.open:sales"])
        .await
        .unwrap();
    let show = async || {
        let admin = s.hub.principal(&s.adm).await;
        let shown = s.hub.auth.show_token(&admin, made.token.id).await.unwrap();
        let held = |name: &str| {
            let entry = shown.gives.iter().find(|g| g.entry == name).unwrap();
            (entry.held.clone(), entry.spaces.len())
        };
        (held("admin"), held("space.open:sales"))
    };
    let star = vec!["*".to_owned()];

    // Demoted: the word still gives all the account has left.
    let mut owner = s.hub.store.user(boss.id).await.unwrap().unwrap();
    owner.role = ServerRole::Viewer;
    s.hub.store.update_user(&owner).await.unwrap();
    let (admin, _) = show().await;
    assert_eq!(admin.0, star);

    // Disabled: the token gives nothing.
    let mut owner = s.hub.store.user(boss.id).await.unwrap().unwrap();
    owner.role = ServerRole::Admin;
    owner.disabled = true;
    s.hub.store.update_user(&owner).await.unwrap();
    let (admin, open) = show().await;
    assert_eq!(admin, (Vec::new(), 0));
    assert_eq!(open, (Vec::new(), 0));
}

/// A shown token lists the permissions of galaxies that its words give. The
/// account is in no galaxy, so it holds none of them.
#[tokio::test]
async fn a_shown_word_of_who_is_in_no_galaxy_holds_nothing_of_one() {
    let s = scoped().await;
    let admin = s.hub.principal(&s.adm).await;
    for word in ["read", "deploy"] {
        let made = s.made_by(&s.owner, &[word]).await.unwrap();
        let shown = s.hub.auth.show_token(&admin, made.token.id).await.unwrap();
        let entry = &shown.gives[0];
        assert!(
            entry.permissions.contains(&"space.open".to_owned()),
            "{word}"
        );
        assert!(!entry.held.is_empty(), "{word}");
        let of_galaxies = |names: &[String]| names.iter().any(|n| n.starts_with("galaxy."));
        assert!(of_galaxies(&entry.permissions), "{word}");
        assert!(!of_galaxies(&entry.held), "{word}");
    }
}

#[tokio::test]
async fn new_entries_wait_for_the_whole_cluster() {
    use openseat_types::release::TOKEN_SCOPES_SERIAL;
    let s = scoped().await;
    let node = s.hub.member_of_release(TOKEN_SCOPES_SERIAL - 1).await;
    let e = s
        .made_by(&s.owner, &["space.open:sales"])
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::RoleClusterMixed, "{e}");
    // The names of nodes are for who may read the Hub's status.
    assert!(!e.message.contains("old-node"), "{e}");
    let e = s.made_by(&s.adm, &["space.open:sales"]).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::RoleClusterMixed, "{e}");
    assert!(e.message.contains("node `old-node`"), "{e}");
    s.made_by(&s.owner, &["read", "deploy:sales"])
        .await
        .unwrap();
    assert!(s.hub.store.leave_member(&node, false).await.unwrap());
    s.made_by(&s.owner, &["space.open:sales"]).await.unwrap();
}

// ------------------------------- the permission for uploaded programs ----

/// Whether the refusal is for the permission itself, and not for roles or
/// token entries as such, which an even older node cannot read.
fn waits_for_uploads(e: &openseat_types::Error) -> bool {
    assert_eq!(e.code, ErrorCode::RoleClusterMixed, "{e}");
    e.message
        .contains("cannot read the permission `space.deploy_binary`")
}

const BINARY_DEPLOYER: &[&str] = &["space.open", "space.deploy", "space.deploy_binary"];

/// D1: an older node drops the name of a permission it does not know from
/// the role it reads, so a role holds the new one only when every node
/// knows it.
#[tokio::test]
async fn a_role_with_the_new_permission_waits_for_the_whole_cluster() {
    use openseat_types::permissions::RoleKind::Space;
    use openseat_types::release::PREBUILT_KINDS_SERIAL;
    let s = scoped().await;
    let auth = &s.hub.auth;
    let admin = s.hub.principal(&s.adm).await;
    auth.create_role(&admin, new_role(Space, "binary-deployer", BINARY_DEPLOYER))
        .await
        .unwrap();
    auth.create_role(&admin, new_role(Space, "deployer", DEPLOYER))
        .await
        .unwrap();
    let node = s.hub.member_of_release(PREBUILT_KINDS_SERIAL - 1).await;

    let made = new_role(Space, "late", BINARY_DEPLOYER);
    let e = auth.create_role(&admin, made.clone()).await.unwrap_err();
    assert!(waits_for_uploads(&e), "{e}");
    assert!(e.message.contains("node `old-node`"), "{e}");
    let checked = auth.check_role_create(&admin, &made).await.unwrap_err();
    assert_eq!(checked, e);
    let e = auth
        .update_role(&admin, Space, "deployer", 1, permissions(BINARY_DEPLOYER))
        .await
        .unwrap_err();
    assert!(waits_for_uploads(&e), "{e}");
    // A role that holds it and keeps it.
    let describe = crate::RoleChange {
        description: Some("Uploads programs".to_owned()),
        ..crate::RoleChange::default()
    };
    let e = auth
        .update_role(&admin, Space, "binary-deployer", 1, describe)
        .await
        .unwrap_err();
    assert!(waits_for_uploads(&e), "{e}");

    // The node knows roles, which came a release earlier: to take the
    // permission from a role, and to make a role without it, waits for
    // nothing.
    auth.update_role(&admin, Space, "binary-deployer", 1, permissions(DEPLOYER))
        .await
        .unwrap();
    auth.create_role(&admin, new_role(Space, "plain", DEPLOYER))
        .await
        .unwrap();

    // The member ended.
    assert!(s.hub.store.leave_member(&node, false).await.unwrap());
    auth.create_role(&admin, made).await.unwrap();
    auth.update_role(&admin, Space, "deployer", 1, permissions(BINARY_DEPLOYER))
        .await
        .unwrap();
}

/// D1: an older node refuses a whole token whose entry it cannot read.
#[tokio::test]
async fn a_token_entry_for_the_new_permission_waits_too() {
    use openseat_types::release::PREBUILT_KINDS_SERIAL;
    let s = scoped().await;
    let node = s.hub.member_of_release(PREBUILT_KINDS_SERIAL - 1).await;
    for entry in ["space.deploy_binary:sales", "space.deploy_binary"] {
        // Beside other entries too, wherever it stands.
        for asked in [&[entry][..], &["read", "space.open:sales", entry][..]] {
            let e = s.made_by(&s.owner, asked).await.unwrap_err();
            assert!(waits_for_uploads(&e), "{asked:?}: {e}");
            assert_eq!(e.code.http_status(), Some(409));
            // The names of nodes are for who may read the Hub's status.
            assert!(!e.message.contains("old-node"), "{e}");
        }
    }
    let e = s
        .made_by(&s.adm, &["space.deploy_binary:sales"])
        .await
        .unwrap_err();
    assert!(waits_for_uploads(&e), "{e}");
    assert!(e.message.contains("node `old-node`"), "{e}");
    assert_eq!(s.tokens().await, 0);
    // The words give the permission too, and every release reads them.
    s.made_by(&s.owner, &["deploy:sales"]).await.unwrap();
    assert!(s.hub.store.leave_member(&node, false).await.unwrap());
    s.made_by(&s.owner, &["space.deploy_binary:sales"])
        .await
        .unwrap();
}

/// AC-18 for the new permission: it is given by who holds it, and a role
/// that manages accounts or access does not give it.
#[tokio::test]
async fn only_who_holds_the_new_permission_gives_it() {
    use openseat_types::permissions::RoleKind::Space;
    let s = scoped().await;
    let auth = &s.hub.auth;
    let admin = s.hub.principal(&s.adm).await;
    let mut keys = Vec::new();
    for (name, holds) in [
        ("binary-deployer", BINARY_DEPLOYER),
        ("deployer", &["space.open", "space.deploy"][..]),
        // All that a rule for a deployer needs, and not the new one.
        (
            "access-keeper",
            &[
                "space.open",
                "space.deploy",
                "space.access.read",
                "space.access.manage",
            ][..],
        ),
    ] {
        let role = auth
            .create_role(&admin, new_role(Space, name, holds))
            .await
            .unwrap();
        keys.push(SpaceRole::parse(&role.key).unwrap());
    }
    let [uploads, deploys, keeper] = keys[..] else {
        panic!("three roles")
    };
    let mine = (RulePrincipal::User(s.mgr.id), keeper);
    s.hub.grant(&s.sales, mine.0, mine.1).await;
    let gives = async |user: &User, role: SpaceRole| {
        let actor = s.hub.principal(user).await;
        let space = s.hub.store.space(s.sales.id).await.unwrap().unwrap();
        auth.set_access(
            &actor,
            space.id,
            space.revision,
            Visibility::Private,
            &[mine, (RulePrincipal::User(s.plain.id), role)],
            &[],
        )
        .await
    };
    let e = gives(&s.mgr, uploads).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::RoleNotHeld, "{e}");
    assert!(e.message.contains("space.deploy_binary"), "{e}");
    gives(&s.mgr, deploys).await.unwrap();
    gives(&s.owner, uploads).await.unwrap();

    // A token: for the manager no, for who was given the role yes.
    let entry = ["space.deploy_binary:sales"];
    let e = s.made_by(&s.mgr, &entry).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::TokenScopeNotHeld, "{e}");
    assert!(e.message.contains("`space.deploy_binary`"), "{e}");
    s.made_by(&s.plain, &entry).await.unwrap();
    let e = s
        .made_by(&s.plain, &["space.deploy_binary:other"])
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::TokenScopeNotHeld, "{e}");
}

// ------------------------------------------ checks that write nothing ----

fn new_role(kind: openseat_types::permissions::RoleKind, name: &str, p: &[&str]) -> crate::NewRole {
    crate::NewRole {
        kind,
        name: name.to_owned(),
        description: String::new(),
        permissions: p.iter().map(|p| (*p).to_owned()).collect(),
        reach: None,
        every_space: None,
    }
}

fn permissions(names: &[&str]) -> crate::RoleChange {
    crate::RoleChange {
        permissions: Some(names.iter().map(|p| (*p).to_owned()).collect()),
        ..crate::RoleChange::default()
    }
}

const DEPLOYER: &[&str] = &[
    "space.open",
    "space.deployments.read",
    "space.settings.read",
    "space.deploy",
];

#[tokio::test]
async fn a_check_of_a_role_refuses_what_the_change_refuses_and_writes_nothing() {
    use openseat_store::repo::RoleRepo;
    use openseat_types::permissions::RoleKind::{Server, Space};
    let s = scoped().await;
    let auth = &s.hub.auth;
    let admin = s.hub.principal(&s.adm).await;
    auth.create_role(&admin, new_role(Space, "deployer", DEPLOYER))
        .await
        .unwrap();
    let held = s
        .hub
        .store
        .role_by_name(Space, "deployer")
        .await
        .unwrap()
        .unwrap();
    let rule = RulePrincipal::User(s.plain.id);
    s.hub
        .grant(&s.sales, rule, SpaceRole::parse(&held.key).unwrap())
        .await;
    // A space role that a server role names (AC-20).
    auth.create_role(&admin, new_role(Space, "named", &["space.open"]))
        .await
        .unwrap();
    let mut namer = new_role(Server, "namer", &[]);
    namer.reach = Some("named".to_owned());
    auth.create_role(&admin, namer).await.unwrap();
    let admin = s.hub.principal(&s.adm).await;
    let team = s.hub.group("team", &[]).await;
    let roles = s.hub.store.list_roles().await.unwrap();
    let events = s.hub.events.kinds();

    // A role to make.
    let mut narrow = new_role(Server, "maker", &["server.spaces.create"]);
    narrow.reach = Some("viewer".to_owned());
    let mut long = new_role(Space, "long", &["space.open"]);
    long.description = "d".repeat(201);
    for (new, code) in [
        (
            new_role(Space, "blind", &["space.logs.read"]),
            ErrorCode::RoleInvalid,
        ),
        (
            new_role(Space, "Bad", &["space.open"]),
            ErrorCode::RoleInvalid,
        ),
        (long, ErrorCode::RoleInvalid),
        (
            new_role(Server, "sneaky", &["server.roles.manage"]),
            ErrorCode::RolePermissionReserved,
        ),
        (
            new_role(Space, "typo", &["space.open", "space.nope"]),
            ErrorCode::RolePermissionUnknown,
        ),
        (narrow, ErrorCode::RoleReachTooNarrow),
        (
            new_role(Space, "deployer", &["space.open"]),
            ErrorCode::ConflictNameTaken,
        ),
    ] {
        let e = auth.check_role_create(&admin, &new).await.unwrap_err();
        assert_eq!(e.code, code, "{}: {e}", new.name);
        let w = auth.create_role(&admin, new).await.unwrap_err();
        assert_eq!(w, e);
    }

    // A role to change.
    let named = |name: &str| crate::RoleChange {
        name: Some(name.to_owned()),
        ..crate::RoleChange::default()
    };
    let described = crate::RoleChange {
        description: Some("x".to_owned()),
        ..crate::RoleChange::default()
    };
    for (kind, name, revision, change, code) in [
        (
            Space,
            "deployer",
            1,
            permissions(&["space.deploy"]),
            ErrorCode::RoleInvalid,
        ),
        (
            Server,
            "account-manager",
            1,
            permissions(&["server.roles.manage"]),
            ErrorCode::RolePermissionReserved,
        ),
        (Space, "owner", 1, described.clone(), ErrorCode::RoleLocked),
        (
            Space,
            "collaborator",
            1,
            named("builder"),
            ErrorCode::RoleSeeded,
        ),
        (
            Space,
            "deployer",
            2,
            described.clone(),
            ErrorCode::ConflictRevision,
        ),
        (
            Space,
            "deployer",
            1,
            named("log-reader"),
            ErrorCode::ConflictNameTaken,
        ),
        (Space, "ghost", 1, described, ErrorCode::RequestNotFound),
    ] {
        let e = auth
            .check_role_update(&admin, kind, name, revision, &change)
            .await
            .unwrap_err();
        assert_eq!(e.code, code, "{name}: {e}");
        let w = auth
            .update_role(&admin, kind, name, revision, change)
            .await
            .unwrap_err();
        assert_eq!(w, e);
    }

    // A role to delete.
    for (kind, name, replace_with, code) in [
        (Space, "deployer", None, ErrorCode::RoleInUse),
        (Space, "deployer", Some("deployer"), ErrorCode::RoleInvalid),
        (Space, "deployer", Some("nowhere"), ErrorCode::RoleNotFound),
        (Space, "viewer", None, ErrorCode::RoleSeeded),
        (Server, "admin", None, ErrorCode::RoleLocked),
        (Server, "account-manager", None, ErrorCode::RoleInUse),
        (Space, "named", None, ErrorCode::RoleInUse),
        (Space, "named", Some("viewer"), ErrorCode::RoleInUse),
    ] {
        let e = auth
            .check_role_delete(&admin, kind, name, replace_with)
            .await
            .unwrap_err();
        assert_eq!(e.code, code, "{name}: {e}");
        let w = auth
            .delete_role(&admin, kind, name, None, replace_with)
            .await
            .unwrap_err();
        assert_eq!(w, e);
    }

    // A role for a group.
    for (role, code) in [
        ("admin", ErrorCode::RoleInvalid),
        ("nowhere", ErrorCode::RoleNotFound),
        ("deployer", ErrorCode::RoleNotFound),
    ] {
        let e = auth
            .check_group_role(&admin, team.id, Some(role))
            .await
            .unwrap_err();
        assert_eq!(e.code, code, "{role}: {e}");
        let w = auth
            .set_group_role(&admin, team.id, team.revision, Some(role))
            .await
            .unwrap_err();
        assert_eq!(w, e);
    }

    // What is allowed is allowed, and nothing of all this was written.
    auth.check_role_create(&admin, &new_role(Space, "fresh", &["space.open"]))
        .await
        .unwrap();
    let given = auth
        .check_group_role(&admin, team.id, Some("account-manager"))
        .await
        .unwrap();
    assert_eq!(given.unwrap().name, "account-manager");
    assert_eq!(
        auth.check_group_role(&admin, team.id, None).await.unwrap(),
        None
    );
    assert_eq!(s.hub.store.list_roles().await.unwrap(), roles);
    assert_eq!(s.hub.events.kinds(), events);

    // Every one asks for the permission of its change first.
    let plain = s.hub.principal(&s.plain).await;
    let refused = [
        auth.check_role_create(&plain, &new_role(Space, "x", &["space.open"]))
            .await
            .unwrap_err(),
        auth.check_role_update(&plain, Space, "ghost", 1, &permissions(&[]))
            .await
            .unwrap_err(),
        auth.check_role_delete(&plain, Space, "ghost", None)
            .await
            .unwrap_err(),
        auth.check_group_role(&plain, team.id, None)
            .await
            .unwrap_err(),
    ];
    for e in refused {
        assert_eq!(e.code, ErrorCode::AuthForbidden, "{e}");
    }
}

#[tokio::test]
async fn a_check_of_an_allowed_change_answers_both_states() {
    use openseat_types::permissions::RoleKind::Space;
    let s = scoped().await;
    let auth = &s.hub.auth;
    let admin = s.hub.principal(&s.adm).await;
    let made = auth
        .create_role(&admin, new_role(Space, "deployer", DEPLOYER))
        .await
        .unwrap();
    let mut more = DEPLOYER.to_vec();
    more.push("space.secrets.edit");
    let planned = auth
        .check_role_update(
            &admin,
            Space,
            "deployer",
            made.revision,
            &permissions(&more),
        )
        .await
        .unwrap();
    let holds = |row: &openseat_store::model::RoleRow| {
        row.permissions.set(Space).contains(Perm::SpaceSecretsEdit)
    };
    assert!(!holds(&planned.was));
    assert!(holds(&planned.becomes));
    assert_eq!(planned.becomes.revision, planned.was.revision);
    assert_eq!(planned.becomes.key, made.key);

    s.hub
        .grant(
            &s.sales,
            RulePrincipal::User(s.plain.id),
            SpaceRole::parse(&made.key).unwrap(),
        )
        .await;
    let planned = auth
        .check_role_delete(&admin, Space, "deployer", Some("viewer"))
        .await
        .unwrap();
    assert_eq!(planned.role.key, made.key);
    assert_eq!((planned.held.rules, planned.held.spaces), (1, 1));
    assert_eq!(planned.replacement.unwrap().name, "viewer");
}

#[tokio::test]
async fn a_delete_with_an_old_revision_is_refused() {
    use openseat_store::repo::RoleRepo;
    use openseat_types::permissions::RoleKind::Space;
    let s = scoped().await;
    let auth = &s.hub.auth;
    let admin = s.hub.principal(&s.adm).await;
    auth.create_role(&admin, new_role(Space, "deployer", DEPLOYER))
        .await
        .unwrap();
    auth.update_role(&admin, Space, "deployer", 1, permissions(&["space.open"]))
        .await
        .unwrap();
    let e = auth
        .delete_role(&admin, Space, "deployer", Some(1), None)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::ConflictRevision, "{e}");
    let there = async || {
        s.hub
            .store
            .role_by_name(Space, "deployer")
            .await
            .unwrap()
            .is_some()
    };
    assert!(there().await);
    auth.delete_role(&admin, Space, "deployer", None, None)
        .await
        .unwrap();
    assert!(!there().await);
}

#[tokio::test]
async fn a_check_of_an_account_asks_what_the_actor_holds() {
    let s = scoped().await;
    let auth = &s.hub.auth;
    let mgr = s.hub.principal(&s.mgr).await;
    let users = s.hub.store.list_users().await.unwrap();
    let events = s.hub.events.kinds();
    let e = auth
        .check_new_user(&mgr, "new", ServerRole::Admin)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::RoleNotHeld, "{e}");
    auth.check_new_user(&mgr, "new", ServerRole::Viewer)
        .await
        .unwrap();
    let e = auth
        .check_new_user(&mgr, "vwr", ServerRole::Viewer)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::ConflictNameTaken, "{e}");
    let disable = UserChange {
        disabled: Some(true),
        ..UserChange::default()
    };
    // A second administrator, so that it is not the last one that refuses.
    s.hub.user("adm2", ServerRole::Admin).await;
    let e = auth
        .check_user_change(&mgr, s.adm.id, &disable)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::RoleTargetExceeds, "{e}");
    auth.check_user_change(&mgr, s.vwr.id, &disable)
        .await
        .unwrap();
    let promote = UserChange {
        role: Some(ServerRole::Admin),
        ..UserChange::default()
    };
    let e = auth
        .check_user_change(&mgr, s.vwr.id, &promote)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::RoleNotHeld, "{e}");
    // A credential given for another account: every space counts (AC-45).
    let e = auth
        .check_password_reset(&mgr, s.owner.id)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::RoleTargetExceeds, "{e}");
    auth.check_password_reset(&mgr, s.vwr.id).await.unwrap();
    // Who may not manage accounts is told that first.
    let plain = s.hub.principal(&s.plain).await;
    let e = auth
        .check_new_user(&plain, "new", ServerRole::Viewer)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthForbidden, "{e}");
    let e = auth
        .check_user_change(&plain, s.vwr.id, &disable)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthForbidden, "{e}");

    assert_eq!(
        s.hub.store.list_users().await.unwrap().len(),
        users.len() + 1
    );
    let vwr = s.hub.store.user(s.vwr.id).await.unwrap().unwrap();
    assert_eq!(vwr, s.vwr);
    let added: Vec<String> = s
        .hub
        .events
        .kinds()
        .split_off(events.len())
        .into_iter()
        .filter(|k| k != "sign_in.succeeded")
        .collect();
    assert_eq!(added, ["role.denied"]);
}

#[tokio::test]
async fn a_check_of_a_group_asks_what_the_actor_holds() {
    let s = scoped().await;
    let auth = &s.hub.auth;
    let admin = s.hub.principal(&s.adm).await;
    auth.create_role(
        &admin,
        new_role(
            openseat_types::permissions::RoleKind::Server,
            "group-manager",
            &["server.groups.read", "server.groups.manage"],
        ),
    )
    .await
    .unwrap();
    let key = auth
        .roles()
        .unwrap()
        .server_by_name("group-manager")
        .unwrap()
        .key
        .clone();
    let keeper = s.hub.user("grp", ServerRole::parse(&key).unwrap()).await;
    let keeper = s.hub.principal(&keeper).await;
    let team = s.hub.group("team", &[&s.adm]).await;
    // An administrator is neither put into a group nor taken out of one by
    // somebody who holds less.
    let target = |r: openseat_types::Result<()>| {
        assert_eq!(r.unwrap_err().code, ErrorCode::RoleTargetExceeds);
    };
    target(auth.check_new_group(&keeper, "new", &[s.adm.id]).await);
    target(auth.check_group_change(&keeper, team.id, &[]).await);
    target(auth.check_group_delete(&keeper, team.id).await);
    auth.check_new_group(&keeper, "new", &[s.vwr.id])
        .await
        .unwrap();
    auth.check_group_change(&keeper, team.id, &[s.adm.id, s.vwr.id])
        .await
        .unwrap();
    // The administrator does all of it, and nothing was written.
    auth.check_group_delete(&admin, team.id).await.unwrap();
    assert_eq!(
        s.hub.store.list_group_members(team.id).await.unwrap().len(),
        1
    );
    assert!(s.hub.store.group_by_name("new").await.unwrap().is_none());
}

#[tokio::test]
async fn a_check_of_the_access_refuses_what_setting_it_refuses() {
    let s = scoped().await;
    let auth = &s.hub.auth;
    // A role with the access of a space and no more: its holder may not
    // give a role that holds more, nor take one away.
    let admin = s.hub.principal(&s.adm).await;
    let keeper = auth
        .create_role(
            &admin,
            new_role(
                openseat_types::permissions::RoleKind::Space,
                "access-keeper",
                &[
                    "space.open",
                    "space.runs.read",
                    "space.access.read",
                    "space.access.manage",
                ],
            ),
        )
        .await
        .unwrap();
    let of = |user: &User, role: SpaceRole| (RulePrincipal::User(user.id), role);
    let keeper = SpaceRole::parse(&keeper.key).unwrap();
    s.hub
        .grant(&s.sales, RulePrincipal::User(s.plain.id), keeper)
        .await;
    s.hub
        .grant(
            &s.sales,
            RulePrincipal::User(s.vwr.id),
            SpaceRole::Collaborator,
        )
        .await;
    let actor = s.hub.principal(&s.plain).await;
    let mine = of(&s.plain, keeper);
    let theirs = of(&s.vwr, SpaceRole::Collaborator);
    let rules = s.hub.store.list_access_rules(s.sales.id).await.unwrap();
    for (what, rules, allowed) in [
        // The rule of the other account is beyond the actor: it is neither
        // changed, not even to less, nor taken away.
        ("changed", vec![mine, of(&s.vwr, SpaceRole::Viewer)], false),
        ("removed", vec![mine], false),
        (
            "given",
            vec![mine, theirs, of(&s.mgr, SpaceRole::Collaborator)],
            false,
        ),
        (
            "within",
            vec![mine, theirs, of(&s.mgr, SpaceRole::Viewer)],
            true,
        ),
    ] {
        let checked = auth
            .check_access(&actor, s.sales.id, Visibility::Private, &rules, &[])
            .await;
        assert_eq!(checked.is_ok(), allowed, "{what}: {checked:?}");
        if let Err(e) = checked {
            assert_eq!(e.code, ErrorCode::RoleNotHeld, "{what}: {e}");
            let w = auth
                .set_access(&actor, s.sales.id, 1, Visibility::Private, &rules, &[])
                .await
                .unwrap_err();
            assert_eq!(w, e, "{what}");
        }
    }
    let after = s.hub.store.list_access_rules(s.sales.id).await.unwrap();
    assert_eq!(after, rules);
}

#[tokio::test]
async fn the_person_behind_a_token_has_no_scope() {
    let s = scoped().await;
    let mut token = s.hub.principal(&s.adm).await;
    token.scopes = Some(entries(vec![TokenScope::Read]));
    token.dashboard = Some(crate::DashboardSession {
        session: token.session.take().unwrap(),
        signed_in_at: Some(T0),
        replaced_at: None,
    });
    token.session_signed_in_at = None;
    let person = token.as_the_person();
    assert_eq!(person.scopes, None);
    assert_eq!(person.dashboard, token.dashboard);
    // It is still never signed in in person.
    assert_eq!(
        (
            person.session,
            person.signed_in_at,
            person.session_signed_in_at
        ),
        (None, None, None)
    );
    let give = |p: crate::Principal| {
        let auth = s.hub.auth.clone();
        async move { auth.check_new_user(&p, "new", ServerRole::Admin).await }
    };
    assert_eq!(
        give(token).await.unwrap_err().code,
        ErrorCode::AuthForbidden
    );
    give(person).await.unwrap();
}

/// AC-51: `admin` is given only by a sign-in or a credential with the word
/// `admin`; no other entries add up to it.
#[tokio::test]
async fn no_entries_but_the_word_admin_add_up_to_giving_admin() {
    use openseat_types::permissions::RoleKind::Server;
    let s = scoped().await;
    let auth = &s.hub.auth;
    let admin = s.hub.principal(&s.adm).await;
    auth.create_role(&admin, new_role(Server, "ops", &["server.status.read"]))
        .await
        .unwrap();
    let ops = auth
        .roles()
        .unwrap()
        .server_by_name("ops")
        .unwrap()
        .key
        .clone();
    let holder = s
        .hub
        .user("ops-member", ServerRole::parse(&ops).unwrap())
        .await;
    // Between them the entries cover all that `admin` holds.
    let all: &[&str] = &["server-role:admin", "space-role:owner"];
    let mixed = s.credential(&s.adm, all).await;
    let refused = |e: openseat_types::Error| {
        assert_eq!(e.code, ErrorCode::RoleNotHeld, "{e}");
        assert!(e.message.contains("`admin`"), "{e}");
    };
    let promote = UserChange {
        role: Some(ServerRole::Admin),
        ..UserChange::default()
    };
    refused(
        auth.create_user(&mixed, "new", None, ServerRole::Admin)
            .await
            .map(|_| ())
            .unwrap_err(),
    );
    assert_eq!(
        s.hub.events.details("role.denied").last().unwrap(),
        &serde_json::json!({ "act": "user.create", "target": "new", "missing": "admin" })
    );
    refused(
        auth.update_user(&mixed, s.vwr.id, s.vwr.revision, promote.clone())
            .await
            .map(|_| ())
            .unwrap_err(),
    );
    refused(
        auth.delete_role(&mixed, Server, "ops", None, Some("admin"))
            .await
            .map(|_| ())
            .unwrap_err(),
    );
    let role_of = async |id| s.hub.store.user(id).await.unwrap().unwrap().role;
    assert_eq!(role_of(s.vwr.id).await, ServerRole::Viewer);
    assert_eq!(role_of(holder.id).await.key().as_deref(), Some(&*ops));
    assert!(s.hub.store.user_by_name("new").await.unwrap().is_none());

    // Any other role it gives as before.
    auth.create_user(&mixed, "pub-new", None, ServerRole::Publisher)
        .await
        .unwrap();
    // The word, and a sign-in, give `admin`.
    let word = s.credential(&s.adm, &["admin"]).await;
    auth.create_user(&word, "adm2", None, ServerRole::Admin)
        .await
        .unwrap();
    auth.update_user(&admin, s.vwr.id, s.vwr.revision, promote)
        .await
        .unwrap();
}

/// AC-55 (2): the names of the nodes that are behind are for who may read
/// the status of the Hub, with the credential in use.
#[tokio::test]
async fn a_node_that_is_behind_is_named_only_to_who_may_read_the_status() {
    use openseat_types::permissions::RoleKind::{Server, Space};
    use openseat_types::release::ROLES_SERIAL;
    let s = scoped().await;
    let auth = &s.hub.auth;
    let admin = s.hub.principal(&s.adm).await;
    let made = auth
        .create_role(&admin, new_role(Space, "deployer", DEPLOYER))
        .await
        .unwrap();
    auth.create_role(
        &admin,
        new_role(
            Server,
            "group-manager",
            &["server.groups.read", "server.groups.manage"],
        ),
    )
    .await
    .unwrap();
    let key = auth
        .roles()
        .unwrap()
        .server_by_name("group-manager")
        .unwrap()
        .key
        .clone();
    let keeper = s.hub.user("grp", ServerRole::parse(&key).unwrap()).await;
    let keeper = s.hub.principal(&keeper).await;
    let narrow = s
        .credential(&s.adm, &["server.roles.manage", "server.groups.manage"])
        .await;
    let admin = s.hub.principal(&s.adm).await;
    let team = s.hub.group("team", &[]).await;
    let node = s.hub.member_of_release(ROLES_SERIAL - 1).await;

    let answers = async |actor: &crate::Principal, roles: bool| {
        let mut messages = Vec::new();
        let mut add = |e: openseat_types::Error| {
            assert_eq!(e.code, ErrorCode::RoleClusterMixed, "{e}");
            messages.push(e.message);
        };
        if roles {
            add(auth
                .create_role(actor, new_role(Space, "late", &["space.open"]))
                .await
                .unwrap_err());
            add(auth
                .update_role(
                    actor,
                    Space,
                    "deployer",
                    made.revision,
                    permissions(DEPLOYER),
                )
                .await
                .unwrap_err());
            add(auth
                .delete_role(actor, Space, "deployer", None, Some("viewer"))
                .await
                .unwrap_err());
        }
        add(auth
            .set_group_role(actor, team.id, team.revision, Some("viewer"))
            .await
            .unwrap_err());
        add(auth
            .create_group_with_role(actor, "new", &[], Some("viewer"))
            .await
            .unwrap_err());
        add(auth
            .update_group_with_role(
                actor,
                team.id,
                team.revision,
                "team",
                &[],
                Some(Some("viewer")),
            )
            .await
            .unwrap_err());
        messages
    };
    for message in answers(&admin, true).await {
        assert!(message.contains("node `old-node`"), "{message}");
    }
    for message in [answers(&narrow, true).await, answers(&keeper, false).await].concat() {
        assert!(!message.contains("old-node"), "{message}");
        assert!(message.contains("A node runs a release"), "{message}");
    }
    assert!(s.hub.store.leave_member(&node, false).await.unwrap());
}

/// AC-18, AC-51: no entries but the word `admin` add up to an
/// administrator, so a credential with a mix of them acts on none.
#[tokio::test]
async fn a_mix_of_entries_acts_on_no_administrator() {
    use openseat_types::permissions::RoleKind::Server;
    let mut config = config();
    config.groups_may_hold_admin = true;
    let hub = hub_with(config).await;
    let adm = hub.user("adm", ServerRole::Admin).await;
    let adm2 = hub.user("adm2", ServerRole::Admin).await;
    let vwr = hub.user("vwr", ServerRole::Viewer).await;
    let auth = &hub.auth;
    let admin = hub.principal(&adm).await;
    auth.create_role(&admin, new_role(Server, "ops", &["server.status.read"]))
        .await
        .unwrap();
    let admin = hub.principal(&adm).await;
    let crew = hub.group("crew", &[&adm2]).await;
    let admins = hub.group("admins", &[]).await;
    let admins = auth
        .set_group_role(&admin, admins.id, admins.revision, Some("admin"))
        .await
        .unwrap();
    let credential = async |texts: &[&str]| {
        let admin = hub.principal(&adm).await;
        let issued = auth.create_token(&admin, asks(texts, None)).await.unwrap();
        auth.authenticate_bearer(&issued.value, None).await.unwrap()
    };
    let mixed = credential(&["server-role:admin", "space-role:owner"]).await;
    let exceeds = |what: &str, r: openseat_types::Result<()>| {
        let e = r.expect_err(what);
        assert_eq!(e.code, ErrorCode::RoleTargetExceeds, "{what}: {e}");
    };
    let disabled = |disabled| UserChange {
        disabled: Some(disabled),
        ..UserChange::default()
    };
    // The account, by each act on its identity. The credential covers every
    // permission, so the refusal and its event name the role `admin`.
    let refused = auth
        .reset_password(&mixed, adm2.id, adm2.revision)
        .await
        .map(|_| ());
    assert_eq!(
        refused.as_ref().unwrap_err().message,
        "`adm2` holds more than you do here: the role `admin`. Only an administrator's sign-in, \
         or a token of an administrator with the scope `admin`, can do this."
    );
    exceeds("a password reset", refused);
    assert_eq!(
        hub.events.details("role.denied"),
        [serde_json::json!({
            "act": "user.reset_password", "target": "adm2", "missing": "admin"
        })]
    );
    exceeds(
        "an identity link",
        auth.link_identity(&mixed, adm2.id, "corp", "s", false)
            .await
            .map(|_| ()),
    );
    exceeds(
        "disabling",
        auth.update_user(&mixed, adm2.id, adm2.revision, disabled(true))
            .await
            .map(|_| ()),
    );
    let off = auth
        .update_user(&admin, adm2.id, adm2.revision, disabled(true))
        .await
        .unwrap();
    exceeds(
        "enabling",
        auth.update_user(&mixed, adm2.id, off.revision, disabled(false))
            .await
            .map(|_| ()),
    );
    let on = auth
        .update_user(&admin, adm2.id, off.revision, disabled(false))
        .await
        .unwrap();
    // By a group: an administrator is not put in or taken out of one, and
    // the role `admin` of a group is not taken away.
    exceeds(
        "leaving a group",
        auth.update_group(&mixed, crew.id, crew.revision, "crew", &[])
            .await
            .map(|_| ()),
    );
    exceeds(
        "a new group",
        auth.create_group(&mixed, "new", &[adm2.id])
            .await
            .map(|_| ()),
    );
    exceeds(
        "deleting the group",
        auth.delete_group(&mixed, crew.id, crew.revision).await,
    );
    for (what, refused) in [
        (
            "the role of a group taken away",
            auth.set_group_role(&mixed, admins.id, admins.revision, None)
                .await
                .map(|_| ()),
        ),
        (
            "admin given to a group",
            auth.set_group_role(&mixed, crew.id, crew.revision, Some("admin"))
                .await
                .map(|_| ()),
        ),
        (
            "a member of a group that holds admin",
            auth.update_group(&mixed, admins.id, admins.revision, "admins", &[vwr.id])
                .await
                .map(|_| ()),
        ),
        (
            "a group that holds admin deleted",
            auth.delete_group(&mixed, admins.id, admins.revision).await,
        ),
    ] {
        let e = refused.expect_err(what);
        assert_eq!(e.code, ErrorCode::RoleNotHeld, "{what}: {e}");
    }
    let now = hub.store.user(adm2.id).await.unwrap().unwrap();
    assert_eq!(now, on);

    // On an account that is no administrator it acts as before.
    auth.reset_password(&mixed, vwr.id, vwr.revision)
        .await
        .unwrap();
    // A token for another administrator is bounded by its entries (AC-37,
    // the exception of AC-51): never the word `admin`.
    let e = auth
        .create_token(&mixed, asks(&["admin"], Some(&adm2)))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthForbidden, "{e}");
    auth.create_token(&mixed, asks(&["server.status.read"], Some(&adm2)))
        .await
        .unwrap();

    // The word, and a sign-in, act on an administrator.
    let word = credential(&["admin"]).await;
    auth.reset_password(&word, adm2.id, on.revision)
        .await
        .unwrap();
    let on = hub.store.user(adm2.id).await.unwrap().unwrap();
    auth.reset_password(&admin, adm2.id, on.revision)
        .await
        .unwrap();
}

/// A role made again under a name starts at revision 1, as the first one
/// did: its key tells them apart.
#[tokio::test]
async fn a_noted_role_is_not_the_one_made_again_under_its_name() {
    use crate::RoleChange;
    use openseat_store::repo::RoleRepo as _;
    use openseat_types::permissions::RoleKind::Space;
    let hub = hub().await;
    let adm = hub.user("adm", ServerRole::Admin).await;
    let admin = hub.principal(&adm).await;
    let auth = &hub.auth;
    let role = || new_role(Space, "reader", &["space.open"]);
    let first = auth.create_role(&admin, role()).await.unwrap();
    auth.delete_role(&admin, Space, "reader", None, None)
        .await
        .unwrap();
    let second = auth.create_role(&admin, role()).await.unwrap();
    assert_eq!(first.revision, second.revision);
    assert_ne!(first.key, second.key);
    let change = || RoleChange {
        description: Some("Another.".into()),
        ..RoleChange::default()
    };
    let e = auth
        .update_noted_role(
            &admin,
            Space,
            "reader",
            &first.key,
            first.revision,
            change(),
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::ConflictRevision, "{e}");
    let e = auth
        .delete_noted_role(&admin, Space, "reader", &first.key, first.revision, None)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::ConflictRevision, "{e}");
    let now = hub.store.role_by_name(Space, "reader").await.unwrap();
    assert_eq!(now.unwrap(), second);
    // The one that was read is changed and deleted.
    let changed = auth
        .update_noted_role(
            &admin,
            Space,
            "reader",
            &second.key,
            second.revision,
            change(),
        )
        .await
        .unwrap();
    auth.delete_noted_role(&admin, Space, "reader", &second.key, changed.revision, None)
        .await
        .unwrap();
    let now = hub.store.role_by_name(Space, "reader").await.unwrap();
    assert!(now.is_none());
}

// ------------------------------------------------- spaces of galaxies ----

/// A private space that a galaxy owns, with an unbound or a galaxy-bound
/// rule. No row is stored, and the accounts are in no galaxy.
mod of_a_galaxy {
    use crate::access::{
        SpaceAccess, Subject, my_role, named_permissions, space_permissions, visible_spaces,
    };
    use crate::permissions::RoleSnapshot;
    use crate::testing::hub;
    use openseat_store::model::{AccessRule, Owner, Principal, ServerRole, Space, SpaceRole};
    use openseat_types::ErrorCode;
    use openseat_types::id::{GalaxyId, GroupId, SpaceId, UserId};
    use openseat_types::permissions::PermSet;
    use openseat_types::project::Visibility;

    fn seeded(key: &str) -> PermSet {
        RoleSnapshot::seeded().space(key).unwrap().perms
    }

    fn rule(space: SpaceId, principal: Principal, galaxy_bound: bool) -> AccessRule {
        AccessRule {
            created_at: 0,
            space_id: space,
            principal,
            role: SpaceRole::Collaborator,
            galaxy_bound,
        }
    }

    #[test]
    fn a_galaxys_space_has_no_owner_among_accounts() {
        for owner in [Owner::Galaxy(GalaxyId::new()), Owner::Unknown] {
            let space = |visibility| SpaceAccess {
                owner,
                visibility,
                rules: &[],
            };
            let account = |role| Subject::seeded(UserId::new(), role, vec![GroupId::new()]);
            for role in [ServerRole::Publisher, ServerRole::Viewer] {
                let subject = account(role);
                let private = space(Visibility::Private);
                assert!(space_permissions(&subject, &private).is_empty());
                assert_eq!(my_role(&subject, &private), None);
                // Visibility counts as in any other space.
                let open = space(Visibility::AllUsers);
                assert_eq!(space_permissions(&subject, &open), seeded("viewer"));
            }
            // What every space gives an administrator is not ownership. The
            // limited form of the same account holds nothing here.
            let adm = account(ServerRole::Admin);
            let private = space(Visibility::Private);
            assert_eq!(space_permissions(&adm, &private), seeded("owner"));
            let limited = crate::access::limited(&adm);
            assert!(space_permissions(&limited, &private).is_empty());
        }
        // An account and a galaxy with the same number are still two.
        let id = UserId::new();
        let galaxy: GalaxyId = id.to_string().parse().unwrap();
        let space = SpaceAccess {
            owner: Owner::Galaxy(galaxy),
            visibility: Visibility::Private,
            rules: &[],
        };
        let subject = Subject::seeded(id, ServerRole::Publisher, Vec::new());
        assert!(space_permissions(&subject, &space).is_empty());
    }

    #[tokio::test]
    async fn a_bound_rule_gives_nothing_to_who_is_in_no_galaxy() {
        let hub = hub().await;
        let pub_owner = hub.user("pub-owner", ServerRole::Publisher).await;
        let mut space: Space = hub.space("ingest", &pub_owner, Visibility::Private).await;
        space.owner = Owner::Galaxy(GalaxyId::new());
        let team = GroupId::new();
        let plain = Subject::seeded(UserId::new(), ServerRole::Publisher, Vec::new());
        let of_team = Subject::seeded(UserId::new(), ServerRole::Publisher, vec![team]);
        for (subject, principal) in [
            (&plain, Principal::User(plain.user_id)),
            (&of_team, Principal::Group(team)),
        ] {
            for bound in [true, false] {
                let rules = [rule(space.id, principal, bound)];
                let access = SpaceAccess::of(&space, &rules);
                let (held, role) = if bound {
                    (PermSet::EMPTY, None)
                } else {
                    (seeded("collaborator"), Some(SpaceRole::Collaborator))
                };
                let case = format!("{principal:?}, bound: {bound}");
                assert_eq!(space_permissions(subject, &access), held, "{case}");
                assert_eq!(my_role(subject, &access), role, "{case}");
                assert_eq!(named_permissions(subject, &access), held, "{case}");
                let seen = visible_spaces(
                    crate::access::Who::User(subject),
                    [(&space, rules.as_slice())],
                );
                assert_eq!(seen.len(), usize::from(!bound), "{case}");
            }
        }
    }

    #[tokio::test]
    async fn no_new_account_is_called_galaxy_something() {
        let hub = hub().await;
        let adm = hub.user("adm", ServerRole::Admin).await;
        let adm = hub.principal(&adm).await;
        let role = ServerRole::Publisher;
        for name in ["galaxy:x", "galaxy:"] {
            let refused = [
                hub.auth.create_user(&adm, name, None, role).await.err(),
                hub.auth.check_new_user(&adm, name, role).await.err(),
                hub.auth.insert_user(name, None, role).await.err(),
            ];
            for error in refused {
                let error = error.expect("the name is refused");
                assert_eq!(error.code, ErrorCode::RequestInvalid);
                assert!(error.message.contains("starts with `galaxy:`"), "{error:?}");
            }
        }
        // A name that only looks like one of these holds a character
        // that no name may hold, so it is refused too: another case, a space before
        // it, a letter of another script, a colon of full width.
        for name in [
            "Galaxy:x",
            "GALAXY:x",
            " galaxy:x",
            "\u{a0}galaxy:x",
            "\u{200b}galaxy:x",
            "g\u{430}laxy:x",
            "galaxy\u{ff1a}x",
            "galaxy\u{a789}x",
        ] {
            let refused = [
                hub.auth.create_user(&adm, name, None, role).await.err(),
                hub.auth.check_new_user(&adm, name, role).await.err(),
                hub.auth.insert_user(name, None, role).await.err(),
            ];
            for error in refused {
                let error = error.unwrap_or_else(|| panic!("{name:?} is accepted"));
                assert_eq!(error.code, ErrorCode::RequestInvalid, "{name:?}");
            }
        }
        for name in ["galaxy", "galaxy-x"] {
            hub.auth.check_new_user(&adm, name, role).await.unwrap();
            let made = hub.auth.create_user(&adm, name, None, role).await.unwrap();
            assert_eq!(made.user.name, name);
        }
    }
}
