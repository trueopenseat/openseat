//! Connections in process, where timing and the database can be steered:
//! refreshing one at a time, a lost refresh, a refresh that finishes after
//! its connection was replaced, a ciphertext copied to another row, keys
//! rotated, pending connections that expire or are too many; and the
//! outbound rules without `integrations.allow_private_hosts`.

#[path = "common/standin.rs"]
mod standin;

use openseat_auth::Principal;
use openseat_hub::startup;
use openseat_hub::state::App;
use openseat_integrations::http::{CallError, DownloadError, Outbound, OutboundConfig};
use openseat_integrations::{Integrations, TokenProblem};
use openseat_store::model;
use openseat_store::model::ServerRole;
use openseat_store::repo::IntegrationRepo;
use openseat_types::ErrorCode;
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::api::integrations::{ConnectionState, IntegrationKind, Sensitive, Template};
use openseat_types::config::HubConfig;
use openseat_types::id::{IntegrationId, UserId};
use standin::{CLIENT_SECRET, StandIn};
use std::net::IpAddr;
use std::sync::Arc;

const PASSWORD: &str = "a long password for the test";
const HOUR: i64 = 3_600_000;
const MINUTE: std::time::Duration = std::time::Duration::from_secs(60);

struct Fixture {
    dir: tempfile::TempDir,
    app: Arc<App>,
    si: StandIn,
    o2: model::Integration,
    admin: UserId,
    other: UserId,
}

fn now() -> i64 {
    openseat_hub::state::now_ms()
}

async fn admin_principal(app: &App, otp: &str) -> Principal {
    let client: IpAddr = [127, 0, 0, 1].into();
    let mut request = TokenRequest {
        username: "admin".to_owned(),
        password: otp.to_owned(),
        label: "test".to_owned(),
        admin: true,
    };
    let refused = app
        .auth
        .exchange_password(&request, client)
        .await
        .unwrap_err();
    let change: PasswordChangeRequired = serde_json::from_value(refused.detail.unwrap()).unwrap();
    app.auth
        .change_password_with_token(&change.change_token, PASSWORD, Some(client))
        .await
        .unwrap();
    request.password = PASSWORD.to_owned();
    let token = app
        .auth
        .exchange_password(&request, client)
        .await
        .unwrap()
        .token;
    app.auth
        .authenticate_bearer(&token, Some(client))
        .await
        .unwrap()
}

async fn fixture() -> Fixture {
    let dir = tempfile::Builder::new()
        .prefix("osh")
        .tempdir_in("/tmp")
        .unwrap();
    let si = StandIn::start(dir.path());
    let config = HubConfig::parse(&format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8443\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
         [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n{1}",
        dir.path().display(),
        si.hub_config(),
    ))
    .unwrap();
    let app = startup::build(config, None).await.unwrap();
    let otp = app.auth.init_admin("admin", None).await.unwrap();
    let principal = admin_principal(&app, &otp.password).await;
    let other = app
        .auth
        .create_user(&principal, "other", None, ServerRole::Publisher)
        .await
        .unwrap()
        .user
        .id;
    let base = si.base();
    let mut o2 = model::Integration {
        id: IntegrationId::new(),
        created_at: now(),
        updated_at: now(),
        revision: 1,
        name: "o2".into(),
        display_name: "Generic".into(),
        template: Template::Oauth2,
        kind: IntegrationKind::User,
        base_url: None,
        endpoints: Some(openseat_types::api::integrations::Endpoints {
            authorize_url: format!("{base}/o2/authorize"),
            token_url: format!("{base}/o2/token"),
            userinfo_url: Some(format!("{base}/o2/userinfo")),
            revoke_url: Some(format!("{base}/o2/revoke")),
            account_id_field: None,
            account_name_field: None,
        }),
        client_id: "o2-client".into(),
        client_secret_key_id: String::new(),
        client_secret_ciphertext: Vec::new(),
        scopes: vec!["files".into()],
    };
    app.integrations
        .seal_client_secret(&mut o2, &Sensitive::new(CLIENT_SECRET))
        .unwrap();
    app.store.insert_integration(&o2).await.unwrap();
    Fixture {
        dir,
        admin: principal.user.id,
        app,
        si,
        o2,
        other,
    }
}

/// Starts a flow and comes back from the service: the flow, the code and
/// the state.
fn started(
    f: &Fixture,
    integrations: &Integrations<openseat_store::sqlite::SqliteStore>,
    session: &str,
) -> (openseat_integrations::Flow, String, String) {
    let (url, flow) = integrations.start(&f.o2, session, now()).unwrap();
    let back = f.si.authorize(&url);
    let query = back.split_once('?').unwrap().1;
    let pairs: std::collections::BTreeMap<String, String> = query
        .split('&')
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| (k.to_owned(), standin::decode(v)))
        .collect();
    (flow, pairs["code"].clone(), pairs["state"].clone())
}

/// Connects `user` to the integration as the pages would, and returns
/// the stored connection.
async fn connect(
    f: &Fixture,
    integrations: &Integrations<openseat_store::sqlite::SqliteStore>,
    user: UserId,
    session: &str,
) -> model::Connection {
    let (url, flow) = integrations.start(&f.o2, session, now()).unwrap();
    let back = f.si.authorize(&url);
    let query = back.split_once('?').unwrap().1;
    let pairs: std::collections::BTreeMap<String, String> = query
        .split('&')
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| (k.to_owned(), standin::decode(v)))
        .collect();
    let (reference, _) = integrations
        .callback(
            &f.o2,
            Some(&flow),
            session,
            user,
            Some(&pairs["code"]),
            Some(&pairs["state"]),
            now(),
        )
        .await
        .unwrap();
    integrations
        .confirm(&reference, user, session, &f.o2, now())
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_refresh_at_a_time_and_a_lost_refresh_breaks_the_connection() {
    let f = fixture().await;
    let i = &f.app.integrations;
    let first = connect(&f, i, f.admin, "s1").await;
    let old = i
        .access_token(f.admin, &f.o2, now())
        .await
        .unwrap()
        .unwrap();
    // Within a minute of its end, the token is refreshed first: by one
    // request, which the others wait for.
    let later = now() + HOUR - 30_000;
    f.si.with(|s| s.refresh_delay_ms = 300);
    let mut tasks = Vec::new();
    for _ in 0..5 {
        let app = Arc::clone(&f.app);
        let o2 = f.o2.clone();
        let user = f.admin;
        tasks.push(tokio::spawn(async move {
            app.integrations
                .access_token(user, &o2, later)
                .await
                .unwrap()
                .unwrap()
        }));
    }
    let mut tokens = Vec::new();
    for task in tasks {
        tokens.push(task.await.unwrap().expose().to_owned());
    }
    assert_eq!(f.si.with(|s| s.refreshes), 1);
    assert!(tokens.iter().all(|t| t == &tokens[0]));
    assert_ne!(tokens[0], old.expose());
    let stored = f
        .app
        .store
        .connection_by_id(first.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.generation, first.generation + 1);

    // The Hub "stopped" after the service issued new tokens: the refresh
    // token it holds was spent. The next refresh is refused: `broken`.
    f.si.with(|s| {
        s.refresh_delay_ms = 0;
        s.refresh.clear();
    });
    let much_later = now() + 3 * HOUR;
    let problem = i
        .access_token(f.admin, &f.o2, much_later)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(problem, TokenProblem::Reconnect(ConnectionState::Broken));
    let stored = f
        .app
        .store
        .connection_by_id(first.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.state, ConnectionState::Broken);
    // And stays so, without asking the service again.
    let asked = f.si.with(|s| s.refreshes);
    assert!(
        i.access_token(f.admin, &f.o2, much_later)
            .await
            .unwrap()
            .is_err()
    );
    assert_eq!(f.si.with(|s| s.refreshes), asked);
    drop(f.dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refresh_that_ends_after_the_connection_was_replaced_writes_nothing() {
    let f = fixture().await;
    let i = &f.app.integrations;
    connect(&f, i, f.admin, "s1").await;
    f.si.with(|s| s.refresh_delay_ms = 1500);
    let app = Arc::clone(&f.app);
    let o2 = f.o2.clone();
    let user = f.admin;
    let later = now() + HOUR - 30_000;
    let refreshing =
        tokio::spawn(async move { app.integrations.access_token(user, &o2, later).await });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    // Meanwhile the user connects again.
    f.si.with(|s| s.refresh_delay_ms = 0);
    let replaced = connect(&f, i, f.admin, "s1").await;
    let outcome = refreshing.await.unwrap().unwrap();
    assert_eq!(
        outcome,
        Err(TokenProblem::Reconnect(ConnectionState::Broken))
    );
    let stored = f
        .app
        .store
        .connection_by_id(replaced.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.tokens, replaced.tokens);
    assert_eq!(stored.generation, replaced.generation);
    assert_eq!(stored.state, ConnectionState::Ok);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_ciphertext_copied_to_another_row_does_not_open_and_rotated_keys_do() {
    let f = fixture().await;
    let i = &f.app.integrations;
    let mine = connect(&f, i, f.admin, "s1").await;
    let theirs = connect(&f, i, f.other, "s2").await;
    // Someone who can write to the database copies the other user's
    // sealed tokens into this user's row.
    let mut forged = mine.clone();
    forged.tokens = theirs.tokens.clone();
    f.app.store.put_connection(&forged).await.unwrap();
    let refused = i.access_token(f.admin, &f.o2, now()).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::StorageDatabaseUnavailable);
    let theirs_token = i
        .access_token(f.other, &f.o2, now())
        .await
        .unwrap()
        .unwrap();

    // A new key; everything sealed again under it still opens.
    openseat_secrets::Keys::add_secret_key(&f.dir.path().join("keys")).unwrap();
    let keys = openseat_secrets::Keys::load_or_create(&f.dir.path().join("keys")).unwrap();
    let settings = i.settings().clone();
    let rotated = Integrations::new(f.app.store.clone(), keys.sealer(), settings).unwrap();
    let (count, skipped) = rotated.reseal_all().await.unwrap();
    // The integration's secret and the other user's tokens; the forged
    // row does not open and is left for its user to connect again.
    assert_eq!((count, skipped), (2, 1));
    for c in f.app.store.list_connections().await.unwrap() {
        let want = if c.user_id == f.other { "2" } else { "1" };
        assert_eq!(c.tokens.key_id, want);
    }
    let integration = f.app.store.integration(f.o2.id).await.unwrap().unwrap();
    assert_eq!(integration.client_secret_key_id, "2");
    assert_eq!(
        rotated
            .access_token(f.other, &integration, now())
            .await
            .unwrap()
            .unwrap()
            .expose(),
        theirs_token.expose()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pending_connections_are_three_at_most_and_end_after_ten_minutes() {
    let f = fixture().await;
    let i = &f.app.integrations;
    let mut started = Vec::new();
    for _ in 0..4 {
        let (url, flow) = i.start(&f.o2, "s1", now()).unwrap();
        let back = f.si.authorize(&url);
        let query = back.split_once('?').unwrap().1.to_owned();
        started.push((flow, query));
    }
    let mut accepted = 0;
    for (n, (flow, query)) in started.iter().enumerate() {
        let pairs: std::collections::BTreeMap<String, String> = query
            .split('&')
            .filter_map(|p| p.split_once('='))
            .map(|(k, v)| (k.to_owned(), standin::decode(v)))
            .collect();
        let result = i
            .callback(
                &f.o2,
                Some(flow),
                "s1",
                f.admin,
                Some(&pairs["code"]),
                Some(&pairs["state"]),
                now(),
            )
            .await;
        if n < 3 {
            result.unwrap();
            accepted += 1;
        } else {
            assert_eq!(result.unwrap_err().code, ErrorCode::AuthThrottled);
        }
    }
    assert_eq!((accepted, i.pending_count()), (3, 3));
    let revoked = f.si.with(|s| s.revoked.len());
    assert_eq!(i.sweep(now() + 9 * 60_000).await, 0);
    assert_eq!(i.sweep(now() + 11 * 60_000).await, 3);
    assert_eq!(i.pending_count(), 0);
    assert_eq!(f.si.with(|s| s.revoked.len()), revoked + 3);
    assert!(
        f.app
            .store
            .connection(f.admin, f.o2.id)
            .await
            .unwrap()
            .is_none()
    );
    // A flow older than ten minutes is refused at the callback.
    let (url, flow) = i.start(&f.o2, "s1", now() - 11 * 60_000).unwrap();
    let back = f.si.authorize(&url);
    let state = flow.state.clone();
    let code = back
        .split("code=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap()
        .to_owned();
    let late = i
        .callback(
            &f.o2,
            Some(&flow),
            "s1",
            f.admin,
            Some(&code),
            Some(&state),
            now(),
        )
        .await
        .unwrap_err();
    assert_eq!(late.code, ErrorCode::RequestInvalid);
}

fn outbound(si: &StandIn, allow: &[&str]) -> Outbound {
    Outbound::new(&OutboundConfig {
        allow_private_hosts: allow.iter().map(|h| (*h).to_owned()).collect(),
        proxy: None,
        extra_roots: Some(std::fs::read(&si.ca_file).unwrap()),
    })
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loopback_private_and_link_local_targets_are_refused_unless_listed() {
    let dir = tempfile::tempdir().unwrap();
    let si = StandIn::start(dir.path());
    let port = si.port;
    let get = |out: &Outbound, url: &str| {
        let out = out.clone();
        let url = reqwest::Url::parse(url).unwrap();
        async move {
            out.send(&url, out.request(reqwest::Method::GET, url.clone()))
                .await
        }
    };
    let none = outbound(&si, &[]);
    for target in [
        format!("https://127.0.0.1:{port}/o2/userinfo"),
        format!("https://localhost:{port}/o2/userinfo"),
        "https://169.254.169.254/latest/meta-data/".to_owned(),
        "https://10.0.0.1/".to_owned(),
        "https://192.168.1.1/".to_owned(),
        "https://[fe80::1]/".to_owned(),
        "https://[::1]/".to_owned(),
    ] {
        let refused = get(&none, &target).await.unwrap_err();
        assert!(
            matches!(refused, CallError::Refused(_)),
            "{target}: {refused:?}"
        );
    }
    assert_eq!(si.requests().len(), 0, "nothing reached the stand-in");
    // Listed, the same address is called.
    let listed = outbound(&si, &["127.0.0.1"]);
    let answer = get(&listed, &format!("https://127.0.0.1:{port}/o2/userinfo"))
        .await
        .unwrap();
    assert_eq!(answer.status, 401);

    // A download redirected to a loopback name that is not listed is not
    // followed, though the name is a download host.
    let sha = standin::sha("x");
    si.with(|s| {
        s.access.insert(
            "t".into(),
            standin::Account {
                id: "1".into(),
                name: "a".into(),
            },
        );
        s.archives.insert(
            sha.clone(),
            standin::tarball("top", &[("openseat.toml", b"x")]),
        );
    });
    let api = reqwest::Url::parse(&format!("https://127.0.0.1:{port}/gh-api")).unwrap();
    let url = reqwest::Url::parse(&format!(
        "https://127.0.0.1:{port}/gh-api/repos/a/b/tarball/{sha}"
    ))
    .unwrap();
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("authorization", "Bearer t".parse().unwrap());
    let into = dir.path().join("archive");
    let refused = listed
        .download(
            url.clone(),
            &api,
            headers.clone(),
            &["localhost".to_owned()],
            1 << 20,
            MINUTE,
            &into,
        )
        .await
        .unwrap_err();
    match refused {
        DownloadError::Unavailable(why) => assert!(why.contains("allow_private_hosts"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert!(
        !si.requests()
            .iter()
            .any(|r| r.target.starts_with("/codeload/"))
    );
    // A redirect to a host that is no download host is not followed
    // either, listed or not.
    let refused = outbound(&si, &["127.0.0.1", "localhost"])
        .download(
            url.clone(),
            &api,
            headers.clone(),
            &[],
            1 << 20,
            MINUTE,
            &into,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(refused, DownloadError::Unavailable(ref why) if why.contains("not one of")),
        "{refused:?}"
    );
    // Both listed: followed, and the token stays with the API host.
    let both = outbound(&si, &["127.0.0.1", "localhost"]);
    let size = both
        .download(
            url,
            &api,
            headers,
            &["localhost".to_owned()],
            1 << 20,
            MINUTE,
            &into,
        )
        .await
        .unwrap();
    assert!(size > 0);
    let codeload: Vec<_> = si
        .requests()
        .into_iter()
        .filter(|r| r.target.starts_with("/codeload/"))
        .collect();
    assert_eq!(codeload.len(), 1);
    assert_eq!(codeload[0].authorization, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refresh_answer_without_a_refresh_token_keeps_the_stored_one() {
    let f = fixture().await;
    let i = &f.app.integrations;
    connect(&f, i, f.admin, "s1").await;
    f.si.with(|s| s.keep_refresh = true);
    let later = now() + HOUR - 30_000;
    let first = i
        .access_token(f.admin, &f.o2, later)
        .await
        .unwrap()
        .unwrap();
    let stored = f
        .app
        .store
        .connection(f.admin, f.o2.id)
        .await
        .unwrap()
        .unwrap();
    assert!(stored.tokens.refresh_ciphertext.is_some());
    // An hour on, the same refresh token refreshes again.
    let second = i
        .access_token(f.admin, &f.o2, later + HOUR)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(first.expose(), second.expose());
    assert_eq!(f.si.with(|s| s.refreshes), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refresh_in_flight_does_not_undo_reconnect_needed() {
    let f = fixture().await;
    let i = &f.app.integrations;
    connect(&f, i, f.admin, "s1").await;
    f.si.with(|s| s.refresh_delay_ms = 1500);
    let app = Arc::clone(&f.app);
    let o2 = f.o2.clone();
    let user = f.admin;
    let later = now() + HOUR - 30_000;
    let refreshing =
        tokio::spawn(async move { app.integrations.access_token(user, &o2, later).await });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    // Meanwhile the administrator changes the scopes.
    let mut changed = f.app.store.integration(f.o2.id).await.unwrap().unwrap();
    changed.scopes = vec!["files".into(), "more".into()];
    f.app
        .store
        .update_integration(&changed, true, now())
        .await
        .unwrap();
    let outcome = refreshing.await.unwrap().unwrap();
    assert_eq!(
        outcome,
        Err(TokenProblem::Reconnect(ConnectionState::Broken))
    );
    let stored = f
        .app
        .store
        .connection(f.admin, f.o2.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.state, ConnectionState::ReconnectNeeded);
    assert_eq!(
        i.access_token(f.admin, &f.o2, later).await.unwrap(),
        Err(TokenProblem::Reconnect(ConnectionState::ReconnectNeeded))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_pending_limit_holds_for_callbacks_that_arrive_together() {
    let f = fixture().await;
    let i = &f.app.integrations;
    let flows: Vec<_> = (0..5).map(|_| started(&f, i, "s1")).collect();
    // Every exchange takes a while: all five are under way at once.
    f.si.with(|s| s.exchange_delay_ms = 500);
    let results = futures_util::future::join_all(flows.iter().map(|(flow, code, state)| {
        i.callback(
            &f.o2,
            Some(flow),
            "s1",
            f.admin,
            Some(code),
            Some(state),
            now(),
        )
    }))
    .await;
    let accepted = results.iter().filter(|r| r.is_ok()).count();
    let throttled = results
        .iter()
        .filter(|r| matches!(r, Err(e) if e.code == ErrorCode::AuthThrottled))
        .count();
    assert_eq!((accepted, throttled), (3, 2));
    assert_eq!(i.pending_count(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tokens_of_a_flow_that_was_not_stored_are_revoked() {
    let f = fixture().await;
    let i = &f.app.integrations;
    // Two flows of one user, confirmed together: one connection is stored,
    // the other flow's tokens are revoked, however the two meet.
    let mut references = Vec::new();
    for session in ["s1", "s2"] {
        let (flow, code, state) = started(&f, i, session);
        let (reference, _) = i
            .callback(
                &f.o2,
                Some(&flow),
                session,
                f.admin,
                Some(&code),
                Some(&state),
                now(),
            )
            .await
            .unwrap();
        references.push((reference, session));
    }
    let (a, b) = tokio::join!(
        i.confirm(&references[0].0, f.admin, references[0].1, &f.o2, now()),
        i.confirm(&references[1].0, f.admin, references[1].1, &f.o2, now()),
    );
    assert!(a.is_ok() || b.is_ok());
    let live = i
        .access_token(f.admin, &f.o2, now())
        .await
        .unwrap()
        .unwrap();
    let left: Vec<String> = f.si.with(|s| s.access.keys().cloned().collect());
    assert_eq!(left, vec![live.expose().to_owned()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revocation_the_service_refuses_is_an_event() {
    let f = fixture().await;
    let i = &f.app.integrations;
    connect(&f, i, f.admin, "s1").await;
    f.si.with(|s| s.refuse_revoke = true);
    assert!(i.disconnect(f.admin, &f.o2).await.unwrap());
    f.app.events.flush().await;
    use openseat_store::repo::EventRepo;
    let events = f.app.store.list_events(None, None, 1000).await.unwrap();
    let failed: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "connection.revoke_failed")
        .collect();
    assert_eq!(failed.len(), 1, "{events:?}");
    assert_eq!(failed[0].detail["integration"], "o2");
    assert_eq!(failed[0].detail["reason"], "disconnected");
    assert_eq!(failed[0].detail["user_id"], f.admin.to_string());
    assert_eq!(failed[0].detail["why"], "the service answered 503");
    assert!(standin::tokens_in(&serde_json::to_string(&events).unwrap()).is_empty());
}

/// A GitHub integration on the stand-in, and a token it accepts.
async fn github(f: &Fixture) -> (model::Integration, Sensitive) {
    let mut gh = model::Integration {
        id: IntegrationId::new(),
        created_at: now(),
        updated_at: now(),
        revision: 1,
        name: "gh".into(),
        display_name: "GitHub".into(),
        template: Template::Github,
        kind: IntegrationKind::User,
        base_url: None,
        endpoints: None,
        client_id: "gh-client".into(),
        client_secret_key_id: String::new(),
        client_secret_ciphertext: Vec::new(),
        scopes: vec!["repo".into()],
    };
    f.app
        .integrations
        .seal_client_secret(&mut gh, &Sensitive::new(CLIENT_SECRET))
        .unwrap();
    f.app.store.insert_integration(&gh).await.unwrap();
    f.si.with(|s| {
        s.access.insert(
            "sbxtok-gh".into(),
            standin::Account {
                id: "1".into(),
                name: "a".into(),
            },
        )
    });
    (gh, Sensitive::new("sbxtok-gh"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tag_is_peeled_to_its_commit_and_an_unusable_commit_id_is_refused() {
    let f = fixture().await;
    let (gh, token) = github(&f).await;
    let i = &f.app.integrations;
    let commit = standin::sha("tagged");
    let tag_object = standin::sha("tag-object");
    f.si.with(|s| {
        s.tags
            .insert(("acme/app".into(), "v1".into()), tag_object.clone());
        s.tag_objects.insert(tag_object.clone(), commit.clone());
    });
    // The tag points to a tag object, which points to the commit.
    assert_eq!(
        i.resolve(&gh, &token, "acme/app", "v1").await.unwrap(),
        commit
    );
    let requests = f.si.requests();
    assert!(
        requests
            .iter()
            .any(|r| r.target == format!("/gh-api/repos/acme/app/git/tags/{tag_object}"))
    );
    // A branch whose commit id is short, not hexadecimal, or missing is
    // refused: nothing is fetched at such an id.
    for bad in [
        "abc123".to_owned(),
        "z".repeat(40),
        format!("{commit}0"),
        String::new(),
    ] {
        f.si.with(|s| {
            s.branches
                .insert(("acme/app".into(), "main".into()), bad.clone())
        });
        let refused = i
            .resolve(&gh, &token, "acme/app", "main")
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::SourceUnavailable, "{bad:?}");
        assert!(refused.message.contains("does not understand"), "{bad:?}");
    }
    // A tag object whose id is not a commit id is not asked for.
    f.si.with(|s| {
        s.tags
            .insert(("acme/app".into(), "v3".into()), "nothex".into());
        s.tag_objects.insert("nothex".into(), commit.clone());
    });
    let before = f.si.requests().len();
    let refused = i.resolve(&gh, &token, "acme/app", "v3").await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::SourceUnavailable);
    assert!(
        !f.si.requests()[before..]
            .iter()
            .any(|r| r.target.contains("/git/tags/"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redirect_on_the_api_host_gets_no_token_and_a_slow_download_is_cut_off() {
    let dir = tempfile::tempdir().unwrap();
    let si = StandIn::start(dir.path());
    let port = si.port;
    let sha = standin::sha("y");
    si.with(|s| {
        s.access.insert(
            "t".into(),
            standin::Account {
                id: "1".into(),
                name: "a".into(),
            },
        );
        s.archives.insert(
            sha.clone(),
            standin::tarball("top", &[("openseat.toml", b"x")]),
        );
        // The archive answer sends the download on to the API's own host.
        s.redirect = standin::Redirect::To(format!("https://127.0.0.1:{port}/codeload/{sha}"));
    });
    let out = outbound(&si, &["127.0.0.1", "localhost"]);
    let api = reqwest::Url::parse(&format!("https://127.0.0.1:{port}/gh-api")).unwrap();
    let url = reqwest::Url::parse(&format!(
        "https://127.0.0.1:{port}/gh-api/repos/a/b/tarball/{sha}"
    ))
    .unwrap();
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("authorization", "Bearer t".parse().unwrap());
    let into = dir.path().join("archive");
    let size = out
        .download(
            url.clone(),
            &api,
            headers.clone(),
            &["127.0.0.1".to_owned()],
            1 << 20,
            MINUTE,
            &into,
        )
        .await
        .unwrap();
    assert!(size > 0);
    let requests = si.requests();
    let first = requests
        .iter()
        .find(|r| r.target.starts_with("/gh-api/"))
        .unwrap();
    assert_eq!(first.authorization.as_deref(), Some("Bearer t"));
    let hop = requests
        .iter()
        .find(|r| r.target.starts_with("/codeload/"))
        .unwrap();
    assert!(hop.host.starts_with("127.0.0.1:"), "{}", hop.host);
    assert_eq!(hop.authorization, None);

    // A service that takes longer than the deadline is cut off, though no
    // single wait reaches the per-read limit.
    si.with(|s| s.download_delay_ms = 2_500);
    let refused = out
        .download(
            url,
            &api,
            headers,
            &["127.0.0.1".to_owned()],
            1 << 20,
            std::time::Duration::from_secs(1),
            &into,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(refused, DownloadError::Unavailable(ref why) if why.contains("source_download_time")),
        "{refused:?}"
    );
}
