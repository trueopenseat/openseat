//! Connections in process, where timing and the database can be steered:
//! refreshing one at a time, a lost refresh, a refresh that finishes after
//! its connection was replaced, a ciphertext copied to another row, keys
//! rotated, pending connections that expire or are too many; and the
//! outbound rules without `integrations.allow_private_hosts`; and token
//! requests on a Hub socket bound in process: refreshing once for many
//! requests, the stored token while the service is away, the metric's
//! labels, and the owner's token judged for the whole space.

#[path = "common/galaxy_world.rs"]
mod galaxy_world;
#[path = "common/standin.rs"]
mod standin;
#[path = "common/types_dir.rs"]
mod types_dir;

use openseat_auth::Principal;
use openseat_hub::startup;
use openseat_hub::state::App;
use openseat_integrations::http::{CallError, DownloadError, Outbound, OutboundConfig};
use openseat_integrations::{Integrations, TokenProblem};
use openseat_store::model;
use openseat_store::model::{Owner, ServerRole};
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
    exporter: opentelemetry_sdk::metrics::InMemoryMetricExporter,
    meters: opentelemetry_sdk::metrics::SdkMeterProvider,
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
        provider: None,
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
    fixture_in("mode = \"subdomain\"\ndomain = \"apps.test\"").await
}

/// The fixture with this `[content]` table.
async fn fixture_in(content: &str) -> Fixture {
    let dir = tempfile::Builder::new()
        .prefix("osh")
        .tempdir_in("/tmp")
        .unwrap();
    let si = StandIn::start(dir.path());
    let config = HubConfig::parse(&format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8443\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
         [content]\n{2}\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
         [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\n[safeguards]\nallow_unprotected = true\n{1}{3}",
        dir.path().display(),
        si.hub_config(),
        content,
        // On Postgres when `OPENSEAT_TEST_POSTGRES` names a server (5.1-C2).
        openseat_store::testing_postgres::database_table_for(dir.path()),
    ))
    .unwrap();
    let exporter = opentelemetry_sdk::metrics::InMemoryMetricExporter::default();
    let meters = opentelemetry_sdk::metrics::SdkMeterProvider::builder()
        .with_reader(opentelemetry_sdk::metrics::PeriodicReader::builder(exporter.clone()).build())
        .build();
    let metrics = openseat_telemetry::Metrics::new(
        &opentelemetry::metrics::MeterProvider::meter(&meters, "test"),
        Arc::new(openseat_telemetry::DropCounts::default()),
    );
    // The Hub's program evaluates the operator's content types; this
    // process is the test program.
    let app = startup::build_with(
        config,
        Some(metrics),
        Arc::new(openseat_auth::SystemClock),
        openseat_hub::eval_child::Checker::new(env!("CARGO_BIN_EXE_openseat-hub")),
    )
    .await
    .unwrap();
    let otp = app.auth.init_admin("admin", None).await.unwrap();
    let principal = admin_principal(&app, &otp.password).await;
    let other = app
        .auth
        .create_user(&principal, "other", None, ServerRole::Publisher)
        .await
        .unwrap()
        .user
        .id;
    let o2 = generic(&app, &si).await;
    Fixture {
        dir,
        exporter,
        meters,
        admin: principal.user.id,
        app,
        si,
        o2,
        other,
    }
}

/// The integration `o2` with the stand-in service, stored.
async fn generic(app: &App, si: &StandIn) -> model::Integration {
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
    o2
}

/// Starts a flow and comes back from the service: the flow, the code and
/// the state.
fn started(
    f: &Fixture,
    integrations: &Integrations<openseat_store::HubStore>,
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
    integrations: &Integrations<openseat_store::HubStore>,
    user: UserId,
    session: &str,
) -> model::Connection {
    connect_to(f, integrations, &f.o2, user, session).await
}

/// [`connect`] to another integration than the fixture's.
async fn connect_to(
    f: &Fixture,
    integrations: &Integrations<openseat_store::HubStore>,
    to: &model::Integration,
    user: UserId,
    session: &str,
) -> model::Connection {
    connect_at(&f.si, integrations, to, user, session).await
}

/// The same with the stand-in service alone.
async fn connect_at(
    si: &StandIn,
    integrations: &Integrations<openseat_store::HubStore>,
    to: &model::Integration,
    user: UserId,
    session: &str,
) -> model::Connection {
    let (url, flow) = integrations.start(to, session, now()).unwrap();
    let back = si.authorize(&url);
    let query = back.split_once('?').unwrap().1;
    let pairs: std::collections::BTreeMap<String, String> = query
        .split('&')
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| (k.to_owned(), standin::decode(v)))
        .collect();
    let (reference, _) = integrations
        .callback(
            to,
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
        .confirm(&reference, user, session, to, now())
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
    let done = rotated.reseal_all().await.unwrap();
    // The integration's secret and the other user's tokens; the forged
    // row does not open and is left for its user to connect again.
    assert_eq!(done.count, 2);
    let admin = openseat_store::repo::UserRepo::user(&f.app.store, f.admin)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        done.left,
        [openseat_integrations::Left {
            what: format!(
                "the tokens of the connection of the user {} to the integration {}",
                admin.name, f.o2.name
            ),
            key_id: "1".to_owned(),
        }]
    );
    // Rows that say they are sealed under the newest key are looked at too.
    let again = rotated.reseal_all().await.unwrap();
    assert_eq!((again.count, again.left), (0, done.left));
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
        private_hosts_key: None,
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

/// One request on a Hub socket: the status and the JSON body.
async fn on_socket(socket: &std::path::Path, path: &str, body: &str) -> (u16, serde_json::Value) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: hub\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.unwrap();
    let text = String::from_utf8_lossy(&answer).into_owned();
    let status = text
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = text.split_once("\r\n\r\n").map_or("", |(_, b)| b);
    (status, serde_json::from_str(body).unwrap_or_default())
}

/// A job of the admin's with `o2` attached as its owner's, its state
/// approved, and `units` Hub sockets bound in process, each for a run made
/// from the approved state.
async fn owner_job(f: &Fixture, units: usize) -> (model::Space, Vec<std::path::PathBuf>, String) {
    bound_space(
        f,
        model::SpaceKind::Job,
        openseat_types::api::hub_socket::AttachedAs::Owner,
        units,
    )
    .await
}

/// `space` with version 1 of a job stored, declaring `region` (default
/// `EMEA`), and made its active version.
async fn with_a_version(f: &Fixture, space: model::Space) -> model::Space {
    use openseat_store::repo::{DeploymentRepo, SpaceRepo};
    let bundle = model::Bundle {
        id: openseat_types::id::BundleId::new(),
        created_at: now(),
        space_id: space.id,
        content_hash: "sha256:aaaa".to_owned(),
        size: 1,
        file_count: 1,
    };
    f.app.store.insert_bundle(&bundle).await.unwrap();
    let plan: openseat_types::plan::VersionPlan = serde_json::from_value(serde_json::json!({
        "kind": "job",
        "plan_version": 1,
        "environment": null,
        "run": {
            "command": ["{tool:quarto}/quarto", "render", "--output-dir", "{output}"],
            "env": {},
            "workdir": "copy",
            "loopback": false
        },
        "outputs": { "index": "index.html" },
        "run_on_deploy": true
    }))
    .unwrap();
    let version = f
        .app
        .store
        .insert_version(&model::Version {
            id: openseat_types::id::VersionId::new(),
            created_at: now(),
            space_id: space.id,
            bundle_id: bundle.id,
            number: 1,
            plan,
            plan_version: openseat_types::plan::PLAN_VERSION,
            definition_version: String::new(),
            environment_id: None,
            interpreter_version: None,
            interpreter_path: None,
            backend: None,
            settings: Default::default(),
            params: serde_json::from_value(serde_json::json!({
                "region": { "type": "string", "default": "EMEA" }
            }))
            .unwrap(),
            image_id: None,
            not_understood: None,
        })
        .await
        .unwrap();
    let mut active = space;
    active.active_version_id = Some(version.id);
    f.app.store.update_space(&active).await.unwrap()
}

/// A space of the admin's of `kind`, with `o2` attached `attached_as`, its
/// state approved, and `units` Hub sockets bound in process.
async fn bound_space(
    f: &Fixture,
    kind: model::SpaceKind,
    attached_as: openseat_types::api::hub_socket::AttachedAs,
    units: usize,
) -> (model::Space, Vec<std::path::PathBuf>, String) {
    use openseat_store::repo::SpaceRepo;
    let now = now();
    let space = model::Space {
        id: openseat_types::id::SpaceId::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        name: "nightly".parse().unwrap(),
        content_type: "script-python".into(),
        kind,
        title: None,
        owner: Owner::User(f.admin),
        visibility: openseat_types::project::Visibility::Private,
        settings: Default::default(),
        active_version_id: None,
        secrets_revision: 0,
        node_id: f.app.deployer.config().node_id.clone(),
        external: None,
        backend: None,
    };
    f.app.store.insert_space(&space).await.unwrap();
    // Its active version, stored: the store refuses a space that points at
    // a version it does not have.
    let space = with_a_version(f, space).await;
    f.app
        .store
        .put_attachment(
            &model::Attachment {
                space_id: space.id,
                integration_id: f.o2.id,
                attached_as,
                attached_by: f.admin,
                attached_at: now,
            },
            space.owner,
        )
        .await
        .unwrap();
    let approved = openseat_deploy::approval::everything(&space, f.admin, now);
    f.app
        .store
        .set_approved(space.id, &approved, now)
        .await
        .unwrap();
    let version = space.active_version_id.unwrap();
    let state = openseat_deploy::approval::unit_digest(&space, version);
    let mut sockets = Vec::new();
    for n in 0..units {
        let dir = f.dir.path().join(format!("unit-{n}"));
        std::fs::create_dir_all(&dir).unwrap();
        let place = openseat_exec::HubSocketPlace::Local {
            peer_uid: std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&dir).unwrap()),
            dir,
        };
        sockets.push(
            f.app
                .hub_sockets
                .bind(
                    &place,
                    &openseat_types::id::InstanceId::new(),
                    space.id,
                    version,
                    Some(state.clone()),
                )
                .unwrap(),
        );
    }
    (space, sockets, state)
}

/// The values of the `openseat.integration` label of the token request
/// metric, with their counts.
fn token_request_labels(f: &Fixture) -> std::collections::BTreeMap<String, u64> {
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
    f.meters.force_flush().unwrap();
    let mut seen = std::collections::BTreeMap::new();
    for resource in f.exporter.get_finished_metrics().unwrap() {
        for scope in resource.scope_metrics() {
            for metric in scope.metrics() {
                if metric.name() != "openseat.integration.token_requests" {
                    continue;
                }
                let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
                    panic!("not a counter");
                };
                for point in sum.data_points() {
                    let label = point
                        .attributes()
                        .find(|kv| kv.key.as_str() == "openseat.integration")
                        .map(|kv| kv.value.to_string())
                        .unwrap_or_default();
                    seen.insert(label, point.value());
                }
            }
        }
    }
    seen
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn owner_token_requests_on_hub_sockets_refresh_once_and_fall_back_to_the_stored_token() {
    let f = fixture().await;
    let connected = connect(&f, &f.app.integrations, f.admin, "s1").await;
    let (_, sockets, _) = owner_job(&f, 3).await;
    let ask = |n: usize| {
        let socket = sockets[n % sockets.len()].clone();
        async move { on_socket(&socket, "/v1/integrations/o2/token", "{}").await }
    };
    let (status, body) = ask(0).await;
    assert_eq!(status, 200, "{body}");
    let first = body["access_token"].as_str().unwrap().to_owned();
    assert!(body["expires_at"].is_string(), "{body}");

    // The token ends within a minute: twenty requests at once, on three
    // sockets of the space, cause one refresh, and all get its token.
    let ends_soon = |c: &model::Connection, at: i64| model::SealedTokens {
        access_expires_at: Some(at),
        ..c.tokens.clone()
    };
    let stored = f
        .app
        .store
        .connection_by_id(connected.id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        f.app
            .store
            .replace_connection_tokens(
                stored.id,
                stored.generation,
                &ends_soon(&stored, now() + 30_000),
                now()
            )
            .await
            .unwrap()
    );
    f.si.with(|s| s.refresh_delay_ms = 300);
    let before = f.si.with(|s| s.refreshes);
    let answers = futures_util::future::join_all((0..20).map(ask)).await;
    assert_eq!(f.si.with(|s| s.refreshes), before + 1);
    let tokens: Vec<&str> = answers
        .iter()
        .map(|(status, body)| {
            assert_eq!(*status, 200, "{body}");
            body["access_token"].as_str().unwrap()
        })
        .collect();
    assert!(tokens.iter().all(|t| *t == tokens[0]));
    assert_ne!(tokens[0], first);
    let refreshed = tokens[0].to_owned();

    // The service is away: the stored token while it lasts, then 503.
    f.si.stop();
    let stored = f
        .app
        .store
        .connection_by_id(connected.id)
        .await
        .unwrap()
        .unwrap();
    f.app
        .store
        .replace_connection_tokens(
            stored.id,
            stored.generation,
            &ends_soon(&stored, now() + 30_000),
            now(),
        )
        .await
        .unwrap();
    let (status, body) = ask(1).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["access_token"], refreshed.as_str());
    let stored = f
        .app
        .store
        .connection_by_id(connected.id)
        .await
        .unwrap()
        .unwrap();
    f.app
        .store
        .replace_connection_tokens(
            stored.id,
            stored.generation,
            &ends_soon(&stored, now() - 1_000),
            now(),
        )
        .await
        .unwrap();
    let (status, body) = ask(2).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (503, Some("integration.unavailable")),
        "{body}"
    );
    assert!(!body.to_string().contains(&refreshed));

    // The metric is labelled with the stored integration's name only: a
    // name the application made up counts as `unknown`.
    for made_up in ["made-up-1", "made-up-2", "O2"] {
        let (status, body) = on_socket(
            &sockets[0],
            &format!("/v1/integrations/{made_up}/token"),
            "{}",
        )
        .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (403, Some("integration.not_attached"))
        );
    }
    let labels = token_request_labels(&f);
    assert_eq!(
        labels.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["o2", openseat_hub::hub_socket::UNKNOWN_INTEGRATION],
        "{labels:?}"
    );
    assert_eq!(labels[openseat_hub::hub_socket::UNKNOWN_INTEGRATION], 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_owners_token_needs_every_unit_of_the_space_made_from_the_approved_state() {
    use openseat_store::repo::SpaceRepo;
    let f = fixture().await;
    connect(&f, &f.app.integrations, f.admin, "s1").await;
    let (space, sockets, _) = owner_job(&f, 2).await;
    let ask = |socket: std::path::PathBuf| async move {
        on_socket(&socket, "/v1/integrations/o2/token", "{}").await
    };
    assert_eq!(ask(sockets[0].clone()).await.0, 200);
    let needed = (409, Some("integration.owner_approval_needed".to_owned()));
    let code =
        |answer: (u16, serde_json::Value)| (answer.0, answer.1["code"].as_str().map(str::to_owned));
    // A unit made from another version, and one whose state the Hub does
    // not know: every socket of the space is refused while either lasts.
    let dir = f.dir.path().join("other-unit");
    std::fs::create_dir_all(&dir).unwrap();
    let place = openseat_exec::HubSocketPlace::Local {
        peer_uid: std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&dir).unwrap()),
        dir,
    };
    let other_version = openseat_types::id::VersionId::new();
    for state in [
        Some(openseat_deploy::approval::unit_digest(
            &space,
            other_version,
        )),
        None,
    ] {
        let unit = openseat_types::id::InstanceId::new();
        let other = f
            .app
            .hub_sockets
            .bind(&place, &unit, space.id, other_version, state)
            .unwrap();
        assert_eq!(code(ask(sockets[0].clone()).await), needed);
        assert_eq!(code(ask(other).await), needed);
        f.app.hub_sockets.release(&unit);
        assert_eq!(ask(sockets[1].clone()).await.0, 200);
    }
    // A unit of a run that is over but could not be stopped (M2 of the
    // second review): every socket is refused until it is known to be gone
    // or its time has passed.
    {
        use openseat_store::repo::RunRepo;
        let stray = model::StrayUnit {
            run_id: openseat_types::id::RunId::new(),
            space_id: space.id,
            instance_id: openseat_types::id::InstanceId::new(),
            until: now() + 600_000,
        };
        f.app.store.put_stray_unit(&stray, now()).await.unwrap();
        assert_eq!(code(ask(sockets[0].clone()).await), needed);
        f.app.store.delete_stray_unit(stray.run_id).await.unwrap();
        assert_eq!(ask(sockets[0].clone()).await.0, 200);
        let past = model::StrayUnit {
            until: now() - 1,
            ..stray
        };
        f.app.store.put_stray_unit(&past, now() - 10).await.unwrap();
        assert_eq!(ask(sockets[0].clone()).await.0, 200);
    }
    // A deployment under way (L1 of the second review: every deployment
    // that is not over counts, though the deploy lock lets a space have
    // only one).
    {
        use openseat_store::repo::DeploymentRepo;
        let bundle = model::Bundle {
            id: openseat_types::id::BundleId::new(),
            created_at: now(),
            space_id: space.id,
            content_hash: "sha256:bbbb".to_owned(),
            size: 1,
            file_count: 1,
        };
        f.app.store.insert_bundle(&bundle).await.unwrap();
        let going = model::Deployment {
            id: openseat_types::id::DeploymentId::new(),
            created_at: now(),
            updated_at: now(),
            revision: 1,
            space_id: space.id,
            bundle_id: Some(bundle.id),
            foreign_bundle_id: None,
            keep_settings: false,
            user_id: f.admin,
            state: model::DeploymentState::Queued,
            error_code: None,
            fault: None,
            version_id: None,
            finished_at: None,
            node_id: f.app.deployer.config().node_id.clone(),
            run_id: None,
            source: None,
            trigger: Default::default(),
        };
        f.app.store.lock_space(&going).await.unwrap();
        assert_eq!(code(ask(sockets[0].clone()).await), needed);
        let ended = model::Deployment {
            state: model::DeploymentState::Failed,
            finished_at: Some(now()),
            updated_at: now(),
            ..going.clone()
        };
        f.app
            .store
            .update_deployment(&ended, model::DeploymentState::Queued)
            .await
            .unwrap();
        assert_eq!(ask(sockets[0].clone()).await.0, 200);
    }
    // The space gets another owner (nothing in the Hub does this yet):
    // what the previous owner attached and approved does not count.
    let mut moved = f.app.store.space(space.id).await.unwrap().unwrap();
    moved.owner = Owner::User(f.other);
    moved.updated_at = now();
    f.app.store.update_space(&moved).await.unwrap();
    assert_eq!(code(ask(sockets[0].clone()).await), needed);
    // The store's lapse removes the attachment as the owner's.
    f.app.store.owner_changed(space.id).await.unwrap();
    assert_eq!(
        code(ask(sockets[0].clone()).await),
        (403, Some("integration.not_attached".to_owned()))
    );
}

/// A run with values is judged against the space's owner when it asks for
/// the token, not when it was started (M1 of the review of 3d.1-B): the
/// owner starts a run with values; while it runs the space gets another
/// owner, who attaches the integration and approves; the run's request is
/// refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_with_values_is_judged_against_the_owner_of_the_moment() {
    use openseat_store::repo::{RunRepo, SpaceRepo};
    let f = fixture().await;
    connect(&f, &f.app.integrations, f.admin, "s1").await;
    let (space, _, state) = owner_job(&f, 0).await;
    let dir = f.dir.path().join("run-unit");
    std::fs::create_dir_all(&dir).unwrap();
    let place = openseat_exec::HubSocketPlace::Local {
        peer_uid: std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&dir).unwrap()),
        dir,
    };
    let unit = openseat_types::id::InstanceId::new();
    let version = space.active_version_id.unwrap();
    let socket = f
        .app
        .hub_sockets
        .bind(&place, &unit, space.id, version, Some(state))
        .unwrap();
    // The owner's own run with values: it was made from the approved state.
    let run = model::Run {
        id: openseat_types::id::RunId::new(),
        created_at: now(),
        updated_at: now(),
        revision: 1,
        space_id: space.id,
        version_id: version,
        version_number: 1,
        trigger: openseat_types::api::runs::RunTrigger::Api,
        retry_of: None,
        attempt: 1,
        requested_by: Some(f.admin),
        state: openseat_types::api::runs::RunState::Running,
        not_before: None,
        exit_code: None,
        reason: None,
        message: None,
        started_at: Some(now()),
        finished_at: None,
        instance_id: Some(unit.clone()),
        time_limit: Some(600_000),
        node_id: f.app.deployer.config().node_id.clone(),
        scheduled_for: None,
        params: serde_json::json!({ "target": "given" })
            .as_object()
            .cloned(),
        params_given: true,
        variant: String::new(),
        has_deadline: false,
        hook_id: None,
    };
    f.app.store.insert_run(&run).await.unwrap();
    let ask = || on_socket(&socket, "/v1/integrations/o2/token", "{}");
    assert_eq!(ask().await.0, 200);

    // The space gets another owner, who connects, attaches the integration
    // as `owner` and approves the space's state, while the run goes on.
    let mut moved = f.app.store.space(space.id).await.unwrap().unwrap();
    moved.owner = Owner::User(f.other);
    moved.updated_at = now();
    let moved = f.app.store.update_space(&moved).await.unwrap();
    f.app.store.owner_changed(space.id).await.unwrap();
    connect(&f, &f.app.integrations, f.other, "s2").await;
    f.app
        .store
        .put_attachment(
            &model::Attachment {
                space_id: space.id,
                integration_id: f.o2.id,
                attached_as: openseat_types::api::hub_socket::AttachedAs::Owner,
                attached_by: f.other,
                attached_at: now(),
            },
            moved.owner,
        )
        .await
        .unwrap();
    let approved = openseat_deploy::approval::everything(&moved, f.other, now());
    f.app
        .store
        .set_approved(space.id, &approved, now())
        .await
        .unwrap();

    // The run's values were given by someone who is not the owner now.
    let (status, body) = ask().await;
    assert_eq!(
        (status, body["code"].as_str()),
        (409, Some("integration.owner_approval_needed")),
        "{body}"
    );
    // Once it is over, a run of the old owner's without values given, on
    // the same unit, does not keep the new owner's token from it.
    let stored = f.app.store.run(run.id).await.unwrap().unwrap();
    let over = model::Run {
        state: openseat_types::api::runs::RunState::Succeeded,
        finished_at: Some(now()),
        updated_at: now(),
        ..stored
    };
    f.app
        .store
        .update_run(&over, openseat_types::api::runs::RunState::Running)
        .await
        .unwrap();
    let plain = model::Run {
        id: openseat_types::id::RunId::new(),
        params: None,
        params_given: false,
        ..run
    };
    f.app.store.insert_run(&plain).await.unwrap();
    assert_eq!(ask().await.0, 200);
}

/// A running run of a variant counts as of an unknown state when its
/// values are no longer those of the variant in the present settings,
/// which the approval covers (C10, L3 of the review of 3d.2-A2).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_variant_run_whose_values_no_longer_hold_withholds_the_owners_token() {
    use openseat_store::repo::{RunRepo, SpaceRepo};
    use openseat_types::api::runs::{RunState, RunTrigger};
    let f = fixture().await;
    connect(&f, &f.app.integrations, f.admin, "s1").await;
    let (space, _, _) = owner_job(&f, 0).await;
    let version = space.active_version_id.unwrap();
    // The variant `north` renders APAC; the owner approves that state.
    let mut with = f.app.store.space(space.id).await.unwrap().unwrap();
    with.settings.variants.insert(
        openseat_types::params::VariantName::parse("north").unwrap(),
        serde_json::from_value(serde_json::json!({ "params": { "region": "APAC" } })).unwrap(),
    );
    with.updated_at = now();
    let with = f.app.store.update_space(&with).await.unwrap();
    let approved = openseat_deploy::approval::everything(&with, f.admin, now());
    f.app
        .store
        .set_approved(space.id, &approved, now())
        .await
        .unwrap();
    let dir = f.dir.path().join("variant-unit");
    std::fs::create_dir_all(&dir).unwrap();
    let place = openseat_exec::HubSocketPlace::Local {
        peer_uid: std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&dir).unwrap()),
        dir,
    };
    let unit = openseat_types::id::InstanceId::new();
    let socket = f
        .app
        .hub_sockets
        .bind(
            &place,
            &unit,
            space.id,
            version,
            Some(openseat_deploy::approval::unit_digest(&with, version)),
        )
        .unwrap();
    let ask = || on_socket(&socket, "/v1/integrations/o2/token", "{}");
    let run_with = |region: &str| model::Run {
        id: openseat_types::id::RunId::new(),
        created_at: now(),
        updated_at: now(),
        revision: 1,
        space_id: space.id,
        version_id: version,
        version_number: 1,
        trigger: RunTrigger::Refresh,
        retry_of: None,
        attempt: 1,
        requested_by: None,
        state: RunState::Running,
        not_before: None,
        exit_code: None,
        reason: None,
        message: None,
        started_at: Some(now()),
        finished_at: None,
        instance_id: Some(unit.clone()),
        time_limit: Some(600_000),
        node_id: f.app.deployer.config().node_id.clone(),
        scheduled_for: None,
        params: serde_json::json!({ "region": region }).as_object().cloned(),
        params_given: false,
        variant: "north".to_owned(),
        has_deadline: false,
        hook_id: None,
    };
    // Its values are the variant's: the token.
    let holds = run_with("APAC");
    f.app.store.insert_run(&holds).await.unwrap();
    let (status, body) = ask().await;
    assert_eq!(status, 200, "{body}");
    let over = model::Run {
        state: RunState::Succeeded,
        finished_at: Some(now()),
        updated_at: now(),
        ..f.app.store.run(holds.id).await.unwrap().unwrap()
    };
    f.app
        .store
        .update_run(&over, RunState::Running)
        .await
        .unwrap();
    // Its values are no longer the variant's: no token, on any socket.
    f.app.store.insert_run(&run_with("AMER")).await.unwrap();
    let (status, body) = ask().await;
    assert_eq!(
        (status, body["code"].as_str()),
        (409, Some("integration.owner_approval_needed")),
        "{body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_host_mode_a_viewers_token_needs_a_custom_domain_at_every_request() {
    use openseat_types::api::hub_socket::AttachedAs;
    // Attached for viewers while the space had a domain, which is gone:
    // refused before the identity token is looked at.
    let f = fixture_in("mode = \"host\"\nhost = \"content.test\"").await;
    let (_, sockets, _) = bound_space(&f, model::SpaceKind::Service, AttachedAs::Viewer, 1).await;
    let (status, body) = on_socket(&sockets[0], "/v1/integrations/o2/token", "{}").await;
    assert_eq!(
        (status, body["code"].as_str()),
        (403, Some("integration.not_attached")),
        "{body}"
    );
    assert!(
        body["message"].as_str().unwrap().contains("custom domain"),
        "{body}"
    );
    // In `subdomain` mode the same request goes on to the identity token.
    let f = fixture().await;
    let (_, sockets, _) = bound_space(&f, model::SpaceKind::Service, AttachedAs::Viewer, 1).await;
    let (status, body) = on_socket(&sockets[0], "/v1/integrations/o2/token", "{}").await;
    assert_eq!(
        (status, body["code"].as_str()),
        (403, Some("integration.identity_invalid")),
        "{body}"
    );
}

/// A part the owner approved earlier and a collaborator changed since is
/// shown with who changed it and what, also after the owner approved
/// another part later (M1 of the fourth review).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unapproved_part_shows_who_changed_it_after_a_later_approval_of_another() {
    use openseat_deploy::approval;
    use openseat_store::repo::EventRepo;
    let f = fixture().await;
    let (space, _, _) = owner_job(&f, 0).await;
    let approved = f.app.store.space_hub(space.id).await.unwrap().approved;
    let t0 = approved.secrets_at.unwrap();
    // A collaborator sets a secret.
    let mut changed = space.clone();
    changed.secrets_revision += 1;
    f.app
        .store
        .insert_events(
            &[openseat_types::event::Event::new("change.started", t0 + 10)
                .space(space.id)
                .actor(f.other, None)
                .detail(serde_json::json!({"kind": "secrets", "names": ["API_KEY"]}))],
        )
        .await
        .unwrap();
    // Then the owner changes a setting, which approves the settings only.
    changed.settings.capacity.max_instances = Some(2);
    let after = approval::after_change(
        &approved,
        &changed,
        f.admin,
        approval::Part::Settings,
        t0 + 20,
    )
    .unwrap();
    let shown = openseat_hub::api::attachments::approval_out(&f.app, &after, &changed)
        .await
        .unwrap();
    assert!(!shown.approved);
    assert_eq!(shown.changed.len(), 1, "{shown:?}");
    assert_eq!(shown.changed[0].part, "secrets");
    assert_eq!(shown.changed[0].by.as_deref(), Some("other"));
    assert_eq!(shown.changed[0].names, ["API_KEY"]);
}

/// A job type of the operator's that needs no tool: its run writes a page.
const PAGE_STAR: &str = r#"content_type(name = "page", api_version = 1, definition_version = "1.0.0",
             kind = "job")

def detect(bundle):
    return None

def plan(ctx):
    return job_plan(
        environment = no_environment(),
        run = run(command = ["/bin/bash", "./render.sh", "{output}"]),
        outputs = outputs(),
        params = params_env() if ctx.params else None,
    )
"#;

/// A bundle of the `page` type, of the project file with `more` appended.
fn page_bundle(more: &str) -> Vec<u8> {
    let project = format!(
        "schema_version = 1\n\n[space]\nname = \"report\"\ntype = \"page\"\n\n\
         [params.region]\ntype = \"string\"\ndefault = \"EMEA\"\n{more}"
    );
    let files = [
        ("openseat.toml", project.as_str()),
        ("render.sh", "#!/bin/bash\necho page > \"$1/index.html\"\n"),
    ];
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    for (path, text) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, path, text.as_bytes())
            .unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

/// Uploads the bundle and deploys it as `user`, with `keep_settings` or
/// not, through the deployer as the API does; the deployment must succeed.
async fn deploy_page(
    f: &Fixture,
    space: openseat_types::id::SpaceId,
    user: UserId,
    keep: bool,
    more: &str,
) {
    let bundle = f
        .app
        .deployer
        .bundles()
        .store_archive(space, &page_bundle(more), now())
        .await
        .unwrap()
        .bundle
        .id;
    let begun = f
        .app
        .deployer
        .create_deployment_of(
            space,
            openseat_deploy::deployment::DeployFrom::Bundle(bundle),
            user,
            false,
            keep,
            openseat_deploy::Asked::by_the_hub(),
        )
        .await
        .unwrap();
    let ended = f.app.deployer.wait_deployment(begun.id).await.unwrap();
    assert_eq!(
        ended.state,
        model::DeploymentState::Succeeded,
        "{:?}",
        f.app.deployer.deployment_error(&ended)
    );
    assert_eq!(ended.keep_settings, keep);
}

/// A variant's values are settings, and the owner's approval covers them
/// (G-3, C23): a deployment by a collaborator that adds a variant keeps the
/// owner's token from the next run; so does an owner's deployment with
/// `keep_settings` after it, which approves the version alone. The
/// owner's approval of the whole state gives the token again. The
/// deployments are real ones, so the part the deployer records is the
/// one under test.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_variant_added_by_a_collaborator_needs_the_owners_approval() {
    use openseat_deploy::approval::{self, Part};
    use openseat_store::repo::{AccessRepo, SpaceRepo};
    let types = types_dir::new();
    std::fs::write(types.path().join("page.star"), PAGE_STAR).unwrap();
    let f = fixture_in(&format!(
        "mode = \"subdomain\"\ndomain = \"apps.test\"\n[content_types]\ndir = \"{}\"",
        types.path().display()
    ))
    .await;
    connect(&f, &f.app.integrations, f.admin, "s1").await;
    let (space, _) = f
        .app
        .deployer
        .ensure_space(&"report".parse().unwrap(), "page", None, None, f.admin)
        .await
        .unwrap();
    f.app
        .store
        .put_attachment(
            &model::Attachment {
                space_id: space.id,
                integration_id: f.o2.id,
                attached_as: openseat_types::api::hub_socket::AttachedAs::Owner,
                attached_by: f.admin,
                attached_at: now(),
            },
            space.owner,
        )
        .await
        .unwrap();
    // The owner's first deployment, and the owner's approval of the whole.
    deploy_page(&f, space.id, f.admin, false, "").await;
    let space = f.app.store.space(space.id).await.unwrap().unwrap();
    f.app
        .store
        .set_approved(
            space.id,
            &approval::everything(&space, f.admin, now()),
            now(),
        )
        .await
        .unwrap();
    let ask = |socket: std::path::PathBuf| async move {
        on_socket(&socket, "/v1/integrations/o2/token", "{}").await
    };
    let needed = (409, Some("integration.owner_approval_needed".to_owned()));
    let code =
        |answer: (u16, serde_json::Value)| (answer.0, answer.1["code"].as_str().map(str::to_owned));
    let dir = f.dir.path().join("variant-units");
    std::fs::create_dir_all(&dir).unwrap();
    let place = openseat_exec::HubSocketPlace::Local {
        peer_uid: std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&dir).unwrap()),
        dir,
    };
    // The next run's unit, made from the space as it is now.
    let next_run = |space: model::Space| {
        let unit = openseat_types::id::InstanceId::new();
        let version = space.active_version_id.unwrap();
        let socket = f
            .app
            .hub_sockets
            .bind(
                &place,
                &unit,
                space.id,
                version,
                Some(approval::unit_digest(&space, version)),
            )
            .unwrap();
        (unit, socket)
    };
    let (unit, socket) = next_run(space.clone());
    assert_eq!(ask(socket).await.0, 200);
    f.app.hub_sockets.release(&unit);

    // A collaborator's deployment of a project file that adds a variant.
    // The deployer asks for the role again once it has the space.
    let rule = model::AccessRule {
        created_at: now(),
        space_id: space.id,
        principal: model::Principal::User(f.other),
        role: model::SpaceRole::Collaborator,
        galaxy_bound: false,
    };
    f.app.store.put_access_rule(&rule).await.unwrap();
    let apac = "\n[variants.apac]\nparams = { region = \"APAC\" }\n";
    deploy_page(&f, space.id, f.other, false, apac).await;
    let deployed = f.app.store.space(space.id).await.unwrap().unwrap();
    assert_ne!(deployed.active_version_id, space.active_version_id);
    assert_eq!(deployed.settings.variants.len(), 1);
    let approved = f.app.store.space_hub(space.id).await.unwrap().approved;
    assert_eq!(
        approval::differing(&approved, &deployed),
        [Part::Version, Part::Settings]
    );
    let (unit, socket) = next_run(deployed.clone());
    assert_eq!(code(ask(socket).await), needed);
    f.app.hub_sockets.release(&unit);

    // The owner deploys with `keep_settings`: the version is approved,
    // the collaborator's variant is not.
    deploy_page(&f, space.id, f.admin, true, apac).await;
    let kept = f.app.store.space(space.id).await.unwrap().unwrap();
    assert_ne!(kept.active_version_id, deployed.active_version_id);
    assert_eq!(kept.settings, deployed.settings);
    let approved = f.app.store.space_hub(space.id).await.unwrap().approved;
    assert_eq!(approved.version_id, kept.active_version_id);
    assert_eq!(approval::differing(&approved, &kept), [Part::Settings]);
    let (unit, socket) = next_run(kept.clone());
    assert_eq!(code(ask(socket.clone()).await), needed);

    // The owner approves the whole state, variant included.
    let approved = approval::everything(&kept, f.admin, now());
    f.app
        .store
        .set_approved(space.id, &approved, now())
        .await
        .unwrap();
    assert_eq!(ask(socket).await.0, 200);
    f.app.hub_sockets.release(&unit);
}

/// Calls the Hub's API in process as the administrator, who owns the
/// spaces of these tests.
async fn as_admin(
    f: &Fixture,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> (u16, serde_json::Value) {
    let client: IpAddr = [127, 0, 0, 1].into();
    let token = f
        .app
        .auth
        .exchange_password(
            &TokenRequest {
                username: "admin".to_owned(),
                password: PASSWORD.to_owned(),
                label: "test".to_owned(),
                admin: true,
                provider: None,
            },
            client,
        )
        .await
        .unwrap()
        .token;
    by_token(f, &token, method, path, body).await
}

/// A request of the API with this token.
async fn by_token(
    f: &Fixture,
    token: &str,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> (u16, serde_json::Value) {
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    let client: IpAddr = [127, 0, 0, 1].into();
    let mut request = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            body.map(|b| b.to_string()).unwrap_or_default(),
        ))
        .unwrap();
    request.extensions_mut().insert(openseat_hub::api::Ctx {
        request_id: "test-request".to_owned(),
        client,
        https: false,
    });
    let response = openseat_hub::api::router(Arc::clone(&f.app))
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

/// C56: an approval given on backend `a` does not count once the space is
/// on `b`. The owner's token is withheld, the API names the backend part
/// and the backend to be approved, approving it again releases the token,
/// and a unit still made from the state on `a` does not get it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_approval_on_one_backend_does_not_release_the_owners_token_on_another() {
    use openseat_deploy::approval;
    use openseat_store::repo::{BackendRepo, SpaceRepo};
    let f = fixture().await;
    connect(&f, &f.app.integrations, f.admin, "s1").await;
    let (space, _, _) = owner_job(&f, 0).await;
    // The space on `a`, approved there, with a run's unit made there.
    f.app
        .store
        .record_space_backend(space.id, "a")
        .await
        .unwrap();
    let on_a = f.app.store.space(space.id).await.unwrap().unwrap();
    f.app
        .store
        .set_approved(
            space.id,
            &approval::everything(&on_a, f.admin, now()),
            now(),
        )
        .await
        .unwrap();
    let version = on_a.active_version_id.unwrap();
    let dir = f.dir.path().join("moved-units");
    std::fs::create_dir_all(&dir).unwrap();
    let place = openseat_exec::HubSocketPlace::Local {
        peer_uid: std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&dir).unwrap()),
        dir,
    };
    let bind = |space: &model::Space| {
        let unit = openseat_types::id::InstanceId::new();
        let socket = f
            .app
            .hub_sockets
            .bind(
                &place,
                &unit,
                space.id,
                version,
                Some(approval::unit_digest(space, version)),
            )
            .unwrap();
        (unit, socket)
    };
    let ask = |socket: std::path::PathBuf| async move {
        let (status, body) = on_socket(&socket, "/v1/integrations/o2/token", "{}").await;
        (status, body["code"].as_str().map(str::to_owned))
    };
    let needed = (409, Some("integration.owner_approval_needed".to_owned()));
    let (unit_a, socket_a) = bind(&on_a);
    assert_eq!(ask(socket_a.clone()).await.0, 200);
    let (status, shown) = as_admin(&f, "GET", "/api/v1/spaces/nightly", None).await;
    assert_eq!(status, 200, "{shown}");
    assert_eq!(shown["owner_approval"]["approved"], true, "{shown}");
    assert_eq!(shown["owner_approval"]["backend"], "a", "{shown}");

    // Moved to `b`: the version, settings and secrets are as approved.
    f.app
        .store
        .set_space_backend(space.id, "a", "b")
        .await
        .unwrap();
    assert_eq!(ask(socket_a.clone()).await, needed);
    let (status, shown) = as_admin(&f, "GET", "/api/v1/spaces/nightly", None).await;
    assert_eq!(status, 200, "{shown}");
    let seen = &shown["owner_approval"];
    assert_eq!(seen["approved"], false, "{seen}");
    assert_eq!(seen["backend"], "b", "{seen}");
    assert_eq!(seen["changed"].as_array().unwrap().len(), 1, "{seen}");
    assert_eq!(seen["changed"][0]["part"], "backend", "{seen}");
    assert_eq!(seen["changed"][0]["approved_backend"], "a", "{seen}");
    assert_ne!(seen["current_state"], seen["approved_state"], "{seen}");
    let on_b = f.app.store.space(space.id).await.unwrap().unwrap();
    let (unit_b, socket_b) = bind(&on_b);
    assert_eq!(ask(socket_b.clone()).await, needed);

    // The owner approves the state seen on `b`.
    let (status, approved) = as_admin(
        &f,
        "POST",
        "/api/v1/spaces/nightly/owner-approval",
        Some(serde_json::json!({ "state": seen["current_state"] })),
    )
    .await;
    assert_eq!(status, 200, "{approved}");
    assert_eq!(approved["approved"], true, "{approved}");
    assert_eq!(approved["backend"], "b", "{approved}");
    let stored = f.app.store.space_hub(space.id).await.unwrap().approved;
    assert_eq!(stored.backend.as_deref(), Some("b"));
    // The unit made on `a` still runs: no unit of the space gets the
    // token while it does.
    assert_eq!(ask(socket_b.clone()).await, needed);
    f.app.hub_sockets.release(&unit_a);
    assert_eq!(ask(socket_b).await.0, 200);
    f.app.hub_sockets.release(&unit_b);

    // A state seen on `b` is not approved once the space is back on `a`.
    f.app
        .store
        .set_space_backend(space.id, "b", "a")
        .await
        .unwrap();
    let (status, refused) = as_admin(
        &f,
        "POST",
        "/api/v1/spaces/nightly/owner-approval",
        Some(serde_json::json!({ "state": approved["current_state"] })),
    )
    .await;
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["code"], "conflict.revision", "{refused}");
}

// Discovery of an `oauth2` service's metadata (the form of an integration).

fn doc(base: &str) -> serde_json::Value {
    serde_json::json!({
        "issuer": format!("{base}/realms/x"),
        "authorization_endpoint": format!("{base}/realms/x/auth"),
        "token_endpoint": format!("{base}/realms/x/token"),
        "userinfo_endpoint": format!("{base}/realms/x/userinfo"),
        "revocation_endpoint": format!("{base}/realms/x/revoke"),
        "claims_supported": ["sub", "email", "preferred_username"],
        "scopes_supported": ["openid", "profile", "email"],
        "grant_types_supported": ["authorization_code", "client_credentials"],
        "jwks_uri": format!("{base}/realms/x/keys"),
    })
}

fn serve(f: &Fixture, path: &str, status: u16, body: &str, location: Option<&str>) {
    f.si.with(|s| {
        s.documents.insert(
            path.to_owned(),
            (status, body.to_owned(), location.map(str::to_owned)),
        );
    });
}

async fn discover(f: &Fixture, url: &str) -> (u16, serde_json::Value) {
    let query = openseat_types::api::integrations::DiscoverIntegration {
        url: url.to_owned(),
    };
    as_admin(
        f,
        "GET",
        &format!("/api/v1/integration-discovery{}", query.to_query()),
        None,
    )
    .await
}

const OIDC: &str = "/realms/x/.well-known/openid-configuration";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn discovery_fills_the_form_from_an_issuer_and_stores_nothing() {
    let f = fixture().await;
    let base = f.si.base();
    serve(&f, OIDC, 200, &doc(&base).to_string(), None);
    let before = f.app.store.list_integrations().await.unwrap().len();
    let (status, body) = discover(&f, &format!("{base}/realms/x/")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        serde_json::json!({
            "issuer": format!("{base}/realms/x"),
            "authorize_url": format!("{base}/realms/x/auth"),
            "token_url": format!("{base}/realms/x/token"),
            "userinfo_url": format!("{base}/realms/x/userinfo"),
            "revoke_url": format!("{base}/realms/x/revoke"),
            "account_id_field": "sub",
            "account_name_field": "preferred_username",
            "scopes_supported": ["openid", "profile", "email"],
            "client_credentials": true,
        })
    );
    assert!(!body.to_string().contains("jwks_uri"));
    assert_eq!(f.app.store.list_integrations().await.unwrap().len(), before);
    // The full address of the document works too, and a document with no
    // optional parts gives no optional fields.
    let mut small = doc(&base);
    for key in [
        "userinfo_endpoint",
        "revocation_endpoint",
        "grant_types_supported",
    ] {
        small.as_object_mut().unwrap().remove(key);
    }
    small["claims_supported"] = serde_json::json!(["email"]);
    serve(
        &f,
        "/other/.well-known/openid-configuration",
        200,
        &small.to_string(),
        None,
    );
    let (status, body) = discover(
        &f,
        &format!("{base}/other/.well-known/openid-configuration"),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["account_name_field"], "email");
    assert_eq!(body["client_credentials"], false);
    for key in ["userinfo_url", "revoke_url", "account_id_field"] {
        assert!(body.get(key).is_none(), "{key}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn discovery_falls_back_to_the_oauth_server_form() {
    let f = fixture().await;
    let base = f.si.base();
    serve(
        &f,
        "/.well-known/oauth-authorization-server/realms/x",
        200,
        &doc(&base).to_string(),
        None,
    );
    let (status, body) = discover(&f, &format!("{base}/realms/x")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["token_url"], format!("{base}/realms/x/token"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn discovery_refuses_a_document_that_is_not_what_it_should_be() {
    let f = fixture().await;
    let base = f.si.base();
    let asked = format!("{base}/realms/x");
    let failed = |(status, body): (u16, serde_json::Value), what: &str| {
        assert_eq!(
            (status, body["code"].as_str()),
            (502, Some("integration.discovery_failed")),
            "{what}: {body}"
        );
        body.to_string()
    };
    // Another issuer than the one asked.
    let mut other = doc(&base);
    other["issuer"] = serde_json::json!("https://evil.example.com/realms/x");
    serve(&f, OIDC, 200, &other.to_string(), None);
    failed(discover(&f, &asked).await, "issuer mismatch");
    // No token endpoint, and a token endpoint that is not https.
    let mut none = doc(&base);
    none.as_object_mut().unwrap().remove("token_endpoint");
    serve(&f, OIDC, 200, &none.to_string(), None);
    failed(discover(&f, &asked).await, "no token endpoint");
    let mut plain = doc(&base);
    plain["token_endpoint"] = serde_json::json!("http://example.com/token");
    serve(&f, OIDC, 200, &plain.to_string(), None);
    failed(discover(&f, &asked).await, "token endpoint over http");
    // An optional address that is not https is left out.
    let mut optional = doc(&base);
    optional["userinfo_endpoint"] = serde_json::json!("http://example.com/u");
    optional["revocation_endpoint"] = serde_json::json!("ftp://example.com/r");
    serve(&f, OIDC, 200, &optional.to_string(), None);
    let (status, body) = discover(&f, &asked).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.get("userinfo_url").is_none() && body.get("revoke_url").is_none());
    assert!(body.get("account_id_field").is_none());
    // A body larger than 256 KiB is not read to the end.
    let mut big = doc(&base);
    big["padding"] = serde_json::json!("x".repeat(300 * 1024));
    serve(&f, OIDC, 200, &big.to_string(), None);
    failed(discover(&f, &asked).await, "oversized");
    // The same with no length given: the cap holds while reading. Without
    // it this valid document would be taken.
    serve(&f, OIDC, 200, &big.to_string(), None);
    f.si.with(|s| {
        s.chunked.insert(OIDC.to_owned());
    });
    failed(discover(&f, &asked).await, "oversized, in chunks");
    let mut small = doc(&base);
    small["padding"] = serde_json::json!("x".repeat(100 * 1024));
    serve(&f, OIDC, 200, &small.to_string(), None);
    let (status, body) = discover(&f, &asked).await;
    assert_eq!(
        status, 200,
        "a chunked answer within the cap is read: {body}"
    );
    f.si.with(|s| {
        s.chunked.clear();
    });
    // A remote body is never repeated.
    serve(&f, OIDC, 500, "SECRET-REMOTE-TEXT", None);
    let shown = failed(discover(&f, &asked).await, "a failing service");
    assert!(!shown.contains("SECRET-REMOTE-TEXT"), "{shown}");
    serve(&f, OIDC, 200, "SECRET-REMOTE-TEXT not json", None);
    let shown = failed(discover(&f, &asked).await, "not json");
    assert!(!shown.contains("SECRET-REMOTE-TEXT"), "{shown}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn discovery_follows_no_redirect_and_takes_only_https_addresses() {
    let f = fixture().await;
    let base = f.si.base();
    serve(
        &f,
        "/moved/.well-known/openid-configuration",
        302,
        "",
        Some(&format!("{base}/target")),
    );
    serve(&f, "/target", 200, &doc(&base).to_string(), None);
    let (status, body) = discover(&f, &format!("{base}/moved")).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (502, Some("integration.discovery_failed")),
        "{body}"
    );
    assert!(
        f.si.requests().iter().all(|r| r.target != "/target"),
        "the redirect was followed"
    );
    for url in [
        "http://example.com/realms/x",
        "not a url",
        "https://user:pw@example.com/x",
    ] {
        let (status, body) = discover(&f, url).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (400, Some("integration.invalid")),
            "{url}: {body}"
        );
    }
    // A private address is refused unless the operator listed it; this
    // fixture lists `127.0.0.1`, so one that is not listed is refused.
    let (status, body) = discover(&f, "https://10.20.30.40/realms/x").await;
    assert_eq!(
        (status, body["code"].as_str()),
        (400, Some("integration.invalid")),
        "{body}"
    );
    // An unknown parameter is refused as any request's.
    let (status, body) = as_admin(
        &f,
        "GET",
        "/api/v1/integration-discovery?url=https%3A%2F%2Fa.example.com&extra=1",
        None,
    )
    .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (400, Some("request.invalid")),
        "{body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn discovery_ends_within_five_seconds() {
    let f = fixture().await;
    let base = f.si.base();
    serve(&f, OIDC, 200, &doc(&base).to_string(), None);
    f.si.with(|s| s.document_delay_ms = 8_000);
    let began = std::time::Instant::now();
    let (status, body) = discover(&f, &format!("{base}/realms/x")).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (502, Some("integration.discovery_failed")),
        "{body}"
    );
    assert!(
        began.elapsed() < std::time::Duration::from_secs(7),
        "{:?}",
        began.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_integration_named_discover_can_be_created_read_changed_and_deleted() {
    let f = fixture().await;
    let (status, body) = as_admin(
        &f,
        "POST",
        "/api/v1/integrations",
        Some(serde_json::json!({"name": "discover", "template": "github", "client_id": "c", "client_secret": "s"})),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let (status, body) = as_admin(&f, "GET", "/api/v1/integrations/discover", None).await;
    assert_eq!(
        (status, body["name"].as_str()),
        (200, Some("discover")),
        "{body}"
    );
    let (status, body) = as_admin(
        &f,
        "PATCH",
        "/api/v1/integrations/discover",
        Some(serde_json::json!({"display_name": "Changed"})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["display_name"], "Changed");
    let (status, body) = as_admin(&f, "DELETE", "/api/v1/integrations/discover", None).await;
    assert_eq!(status, 204, "{body}");
    let (status, _) = as_admin(&f, "GET", "/api/v1/integrations/discover", None).await;
    assert_eq!(status, 404);
    // The discovery route is its own, and still answers.
    let (status, body) = discover(&f, "https://10.20.30.40/").await;
    assert_eq!(
        (status, body["code"].as_str()),
        (400, Some("integration.invalid")),
        "{body}"
    );
}

// -------------------------------------------------- spaces of a galaxy ----

/// A page of the Hub for the administrator, signed in with the password:
/// a `GET`, or the `POST` of a form.
async fn as_admin_in_a_browser(f: &Fixture, path: &str, form: Option<String>) -> (u16, String) {
    let (status, body, _) = in_a_browser(&f.app, "admin", PASSWORD, path, form).await;
    (status, body)
}

/// The same for any account, with where the answer sends the browser.
async fn in_a_browser(
    app: &Arc<App>,
    name: &str,
    password: &str,
    path: &str,
    form: Option<String>,
) -> (u16, String, String) {
    use http_body_util::BodyExt;
    use openseat_auth::session::CookieKind;
    use tower::ServiceExt;
    let client: IpAddr = [127, 0, 0, 1].into();
    let signed_in = app.auth.sign_in(name, password, client).await.unwrap();
    let cookie = app
        .auth
        .cookies()
        .set(CookieKind::Session, &signed_in.value, false)
        .unwrap();
    let mut request = axum::http::Request::builder()
        .method(if form.is_some() { "POST" } else { "GET" })
        .uri(path)
        .header("cookie", cookie.split(';').next().unwrap())
        .header("origin", app.hub_origin.clone())
        .header("content-type", "application/x-www-form-urlencoded")
        .body(axum::body::Body::from(form.unwrap_or_default()))
        .unwrap();
    request.extensions_mut().insert(openseat_hub::api::Ctx {
        request_id: "test-request".to_owned(),
        client,
        https: false,
    });
    let response = openseat_hub::api::router(Arc::clone(app))
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status().as_u16();
    let location = response.headers().get("location");
    let location = location.map_or("", |l| l.to_str().unwrap()).to_owned();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        String::from_utf8_lossy(&body).into_owned(),
        location,
    )
}

/// One request without a body on a Hub socket.
async fn asked_on_socket(socket: &std::path::Path, line: &str) -> (u16, serde_json::Value) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    let request = format!("{line} HTTP/1.1\r\nHost: hub\r\nContent-Length: 0\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.unwrap();
    let text = String::from_utf8_lossy(&answer).into_owned();
    let status = text.split(' ').nth(1).and_then(|s| s.parse().ok());
    let body = text.split_once("\r\n\r\n").map_or("", |(_, b)| b);
    (
        status.unwrap_or(0),
        serde_json::from_str(body).unwrap_or_default(),
    )
}

/// Nobody is asked to let a space of an owner that is not known use their
/// account; a grant that is stored with the space's own owner counts for
/// nothing and is not touched; and the Hub socket of a unit that still runs
/// gives nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_consent_and_no_token_for_a_space_of_an_unknown_owner() {
    use openseat_store::repo::SpaceRepo;
    use openseat_store::testing_galaxies as newer;
    use openseat_types::api::hub_socket::AttachedAs;
    let f = fixture().await;
    let store = &f.app.store;
    connect(&f, &f.app.integrations, f.admin, "s1").await;
    let (space, sockets, _) =
        bound_space(&f, model::SpaceKind::Service, AttachedAs::Viewer, 1).await;
    store.set_self_access(space.id, true, now()).await.unwrap();
    let page = format!("/auth/connect?space={}&integration=o2", space.id);
    // As long as an account owns it, it asks and is answered.
    let (status, body) = as_admin_in_a_browser(&f, &page, None).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("value=\"agree\""), "{body}");
    let form = |decision: &str| Some(answer_of(&body, decision));
    let (status, said) = as_admin_in_a_browser(&f, "/auth/consent", form("agree")).await;
    assert_eq!(status, 303, "{said}");
    let mut grant = store
        .grant(f.admin, space.id, f.o2.id)
        .await
        .unwrap()
        .expect("the consent is stored");
    let (status, said) = asked_on_socket(&sockets[0], "GET /v1/space/versions").await;
    assert_eq!(status, 200, "{said}");

    newer::add_newer_schema(store).await.unwrap();
    let owner = Owner::Unknown;
    store.delete_grant(grant.id).await.unwrap();
    newer::write_owners(store, space.id, None, None)
        .await
        .unwrap();
    // The grant a newer release would store.
    grant.id = openseat_types::id::GrantId::new();
    grant.owner = owner;
    newer::insert_grant(store, &grant).await.unwrap();
    let stored = store.grant_by_id(grant.id).await.unwrap().unwrap();
    let of_space = store.space(space.id).await.unwrap().unwrap().owner;
    assert_eq!((stored.owner, of_space), (owner, owner));

    for (path, form) in [
        (page.as_str(), None),
        ("/auth/consent", form("agree")),
        ("/auth/consent", form("decline")),
    ] {
        let what = format!("{path} {form:?}");
        let (status, body) = as_admin_in_a_browser(&f, path, form).await;
        assert_eq!(status, 503, "{what}: {body}");
        let why = "an owner that this node cannot read";
        assert!(body.contains(why), "{what}: {body}");
        assert!(!body.contains("value=\"agree\""), "{what}: {body}");
    }
    // Whatever its unit asks: a token, or the state of the space.
    for line in [
        "POST /v1/integrations/o2/token",
        "POST /v1/integrations/nothing-here/token",
        "GET /v1/space",
        "GET /v1/space/instances",
        "GET /v1/space/versions",
        "POST /v1/space/runs",
    ] {
        let (status, body) = asked_on_socket(&sockets[0], line).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (503, Some("node.space_elsewhere")),
            "{line}: {body}"
        );
    }
    let left = store.grant_by_id(grant.id).await.unwrap();
    assert_eq!(left, Some(stored));
    assert_eq!(store.grants_of_user(f.admin).await.unwrap().len(), 1);
}

/// The form of a consent page as a browser sends it: every hidden field, and
/// the decision.
fn answer_of(html: &str, decision: &str) -> String {
    let mut form = String::new();
    for field in html.split("<input type=\"hidden\" name=\"").skip(1) {
        let (name, rest) = field.split_once("\" value=\"").unwrap();
        let value = rest.split_once('"').unwrap().0;
        assert!(!value.contains('&'), "{value}");
        let value = openseat_types::api::encode_segment(value);
        form.push_str(&format!("{name}={value}&"));
    }
    assert!(form.contains("space="), "no form: {html}");
    form + &format!("decision={decision}")
}

const NEED: (u16, &str) = (409, "integration.consent_needed");
const NOT_ATTACHED: (u16, &str) = (403, "integration.not_attached");
const TOKEN: (u16, &str) = (200, "");

/// The accounts and galaxies of the plan with the integration `o2` and its
/// service.
struct Team {
    hub: galaxy_world::Hub,
    si: StandIn,
    dir: tempfile::TempDir,
    o2: model::Integration,
}

impl Team {
    async fn start() -> Team {
        let dir = tempfile::Builder::new()
            .prefix("osh")
            .tempdir_in("/tmp")
            .unwrap();
        let si = StandIn::start(dir.path());
        let hub = galaxy_world::world_with(&si.hub_config()).await;
        let o2 = generic(&hub.app, &si).await;
        Team { hub, si, dir, o2 }
    }

    /// A space made by `who` in `at`, with `o2` attached for its viewers.
    async fn space(&self, who: &str, at: &str, name: &str) -> model::Space {
        let body = serde_json::json!({"name": name, "type": "fastapi"});
        let made = self.hub.post(who, at, body).await;
        assert_eq!(made.outcome(), (201, None), "{}", made.json());
        self.attach(who, name).await;
        self.stored(name).await
    }

    async fn attach(&self, who: &str, name: &str) {
        let path = format!("/api/v1/spaces/{name}/integrations/o2");
        let body = Some(serde_json::json!({"as": "viewer"}));
        let token = self.hub.token(who);
        let done = self.hub.send(token, "PUT", &path, None, body).await;
        assert_eq!(done.outcome(), (200, None), "{}", done.json());
    }

    async fn stored(&self, name: &str) -> model::Space {
        use openseat_store::repo::SpaceRepo;
        let found = self.hub.app.store.space_by_name(name).await.unwrap();
        found.expect("the space")
    }

    async fn connect(&self, who: &str) -> model::Connection {
        let user = self.hub.id_of(who).await;
        connect_at(&self.si, &self.hub.app.integrations, &self.o2, user, who).await
    }

    async fn browse(&self, who: &str, path: &str, form: Option<String>) -> (u16, String, String) {
        in_a_browser(&self.hub.app, who, galaxy_world::PASSWORD, path, form).await
    }

    /// The consent page of the space for this account.
    async fn page(&self, who: &str, space: &model::Space) -> String {
        let path = format!("/auth/connect?space={}&integration=o2", space.id);
        let (status, body, _) = self.browse(who, &path, None).await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("value=\"agree\""), "{body}");
        body
    }

    /// Sends this page's form with Agree; whether the agreement was taken.
    /// Otherwise the browser is sent to the page again.
    async fn agree_on(&self, who: &str, page: &str) -> bool {
        let form = Some(answer_of(page, "agree"));
        let (status, body, to) = self.browse(who, "/auth/consent", form).await;
        assert_eq!(status, 303, "{body}");
        !to.starts_with("/auth/connect?")
    }

    async fn agree(&self, who: &str, space: &model::Space) {
        let page = self.page(who, space).await;
        assert!(self.agree_on(who, &page).await);
    }

    async fn grant(&self, who: &str, space: &model::Space) -> Option<model::Grant> {
        let user = self.hub.id_of(who).await;
        let store = &self.hub.app.store;
        store.grant(user, space.id, self.o2.id).await.unwrap()
    }

    /// The Hub socket of a unit of the space.
    fn unit(&self, space: &model::Space) -> std::path::PathBuf {
        let id = openseat_types::id::InstanceId::new();
        let dir = self.dir.path().join(id.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        let place = openseat_exec::HubSocketPlace::Local {
            peer_uid: std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&dir).unwrap()),
            dir,
        };
        let version = openseat_types::id::VersionId::new();
        let sockets = &self.hub.app.hub_sockets;
        sockets.bind(&place, &id, space.id, version, None).unwrap()
    }

    /// What an application is sent of a request of this account.
    async fn identity(&self, who: &str, space: &model::Space) -> String {
        self.identity_for(who, space, HOUR).await
    }

    /// The same, of a content session that ends after `lasts` milliseconds.
    async fn identity_for(&self, who: &str, space: &model::Space, lasts: i64) -> String {
        use openseat_store::repo::SessionRepo;
        use openseat_types::ports::SignPurpose;
        let app = &self.hub.app;
        let client: IpAddr = [127, 0, 0, 1].into();
        let signed_in = app
            .auth
            .sign_in(who, galaxy_world::PASSWORD, client)
            .await
            .unwrap();
        let hash = openseat_secrets::token_hash(signed_in.value.as_str());
        let session = app.store.session_by_hash(&hash).await.unwrap().unwrap();
        let content = model::ContentSession {
            id: model::ContentSessionId::new(),
            created_at: now(),
            updated_at: now(),
            revision: 1,
            session_id: session.id,
            at: None,
            value_hash: format!("{}-{who}", session.id),
            expires_at: now() + lasts,
        };
        app.store.insert_content_session(&content).await.unwrap();
        let claims = serde_json::json!({
            "user_id": session.user_id.to_string(),
            "space_id": space.id.to_string(),
            "content_session": content.id.to_string(),
        });
        app.signer
            .sign(SignPurpose::Identity, claims.to_string().as_bytes())
    }

    /// Asks for a token of the viewer on the socket.
    async fn ask(&self, socket: &std::path::Path, identity: &str) -> (u16, serde_json::Value) {
        let body = serde_json::json!({"identity": identity}).to_string();
        on_socket(socket, "/v1/integrations/o2/token", &body).await
    }

    /// Makes the role; its name.
    async fn role(&self, body: serde_json::Value) -> String {
        let made = self.hub.post("adm", "/api/v1/roles", body).await;
        assert_eq!(made.outcome(), (201, None), "{}", made.json());
        made.json()["name"].as_str().unwrap().to_owned()
    }

    /// Gives the group these members alone.
    async fn regroup(&self, group: &str, members: &[&str]) {
        let path = format!("/api/v1/groups/{group}");
        let now = self.hub.get("adm", &path).await.json();
        let revision = now["revision"].as_i64().unwrap();
        let body = Some(serde_json::json!({"name": group, "members": members}));
        let done = self.hub.change("adm", "PUT", &path, revision, body).await;
        assert_eq!(done.outcome(), (200, None), "{}", done.json());
    }

    async fn join(&self, who: &str, galaxy: &str, name: &str, role: &str) {
        let path = format!("/api/v1/galaxies/{galaxy}/members/user/{name}");
        let body = Some(serde_json::json!({"role": role}));
        let done = self.hub.change(who, "PUT", &path, 0, body).await;
        assert_eq!(done.outcome(), (200, None), "{}", done.json());
    }
}

/// The status and the code of an answer on a socket.
fn told(answer: &(u16, serde_json::Value)) -> (u16, &str) {
    (answer.0, answer.1["code"].as_str().unwrap_or(""))
}

/// GX-62: who controls a galaxy's space is told by source, and a change of
/// it asks the viewer again, whether it comes before the agreement or after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_grant_ends_when_the_galaxys_control_changes() {
    let t = Team::start().await;
    let spaces = "/api/v1/galaxies/analytics/spaces";
    let board = t.space("gpub", spaces, "board").await;
    // A group that deploys by a rule of the space.
    let body = serde_json::json!({"name": "crew", "members": ["pub-plain"]});
    let made = t.hub.post("adm", "/api/v1/groups", body).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let rules = serde_json::json!({"visibility": "private", "rules": [
        {"principal_kind": "group", "principal": "crew", "role": "collaborator"},
        {"principal_kind": "group", "principal": "team", "role": "viewer"},
    ]});
    let done = t
        .hub
        .change(
            "gown",
            "PUT",
            "/api/v1/spaces/board/access",
            board.revision,
            Some(rules),
        )
        .await;
    assert_eq!(done.outcome(), (200, None), "{}", done.json());

    t.connect("vwr").await;
    let page = t.page("vwr", &board).await;
    for told in [
        "belongs to the galaxy <strong>analytics</strong>",
        "Whoever may deploy or change its settings or secrets controls its code",
        "asked again when the members or the roles of the galaxy change",
        "not asked again when the space's own rules or the members of a group change",
        "<li>The galaxy role <strong>admin</strong>: 1 person</li>",
        "<li>The galaxy role <strong>owner</strong>: 1 person</li>",
        "<strong>gpub</strong>",
        "<strong>crew</strong>",
        "administrators (2)",
    ] {
        assert!(page.contains(told), "{told}: {page}");
    }
    // The role `member`, and a rule that only opens, control nothing.
    assert!(!page.contains("<strong>member</strong>"), "{page}");
    assert!(!page.contains("<strong>team</strong>"), "{page}");

    assert!(t.agree_on("vwr", &page).await);
    let socket = t.unit(&board);
    let identity = t.identity("vwr", &board).await;
    let ask = async || t.ask(&socket, &identity).await;
    let given = ask().await;
    assert_eq!(told(&given), TOKEN, "{}", given.1);
    assert!(t.grant("vwr", &board).await.unwrap().last_used_at.is_some());

    // What happens in another galaxy asks nobody here.
    t.join("adm2", "finance", "pub-plain", "admin").await;
    assert_eq!(told(&ask().await), TOKEN);

    // One more who deploys here.
    let publishers = "<li>The galaxy role <strong>publisher</strong>: ";
    assert!(!page.contains(&format!("{publishers}2 people</li>")));
    let before = t.page("vwr", &board).await;
    t.join("gown", "analytics", "pub-plain", "admin").await;
    let refused = ask().await;
    assert_eq!(told(&refused), NEED, "{}", refused.1);
    assert!(refused.1["url"].as_str().unwrap().contains("/auth/connect"));
    assert_eq!(t.grant("vwr", &board).await, None);
    // The page of before was read under other controllers.
    assert!(!t.agree_on("vwr", &before).await);
    assert_eq!(t.grant("vwr", &board).await, None);
    let page = t.page("vwr", &board).await;
    let more = "<li>The galaxy role <strong>admin</strong>: 2 people</li>";
    assert!(page.contains(more), "{page}");
    assert!(t.agree_on("vwr", &page).await);
    assert_eq!(told(&ask().await), TOKEN);

    // A galaxy role that is held there gives something else.
    let one = "/api/v1/roles/galaxy/admin";
    let role = t.hub.get("adm", one).await.json();
    let revision = role["revision"].as_i64().unwrap();
    let body = serde_json::json!({"space_role": "viewer"});
    let done = t
        .hub
        .change("adm", "PATCH", one, revision, Some(body))
        .await;
    assert_eq!(done.outcome(), (200, None), "{}", done.json());
    assert_eq!(told(&ask().await), NEED);
    assert_eq!(t.grant("vwr", &board).await, None);
    let page = t.page("vwr", &board).await;
    assert!(!page.contains("role <strong>admin</strong>"), "{page}");
    // The same role is changed on another node, which this one was not told:
    // the page is made from the roles as they are stored.
    use openseat_store::repo::RoleRepo;
    let store = &t.hub.app.store;
    let kind = openseat_types::permissions::RoleKind::Galaxy;
    let mut role = store.role(kind, "admin").await.unwrap().unwrap();
    role.space_role = Some("owner".to_owned());
    store.update_role(&role).await.unwrap();
    assert!(!t.agree_on("vwr", &page).await);
    let page = t.page("vwr", &board).await;
    assert!(page.contains(more), "{page}");

    // A creator who left the galaxy has a rule that counts again when the
    // account returns, which asks nobody if it comes by a group.
    let revision = t.hub.member_revision("user", "gpub").await;
    let path = "/api/v1/galaxies/analytics/members/user/gpub";
    let gone = t.hub.change("gown", "DELETE", path, revision, None).await;
    assert_eq!(gone.status, 204);
    let page = t.page("vwr", &board).await;
    let (now, later) = page.split_once("</ul>").unwrap();
    assert!(!now.contains("gpub"), "{page}");
    let left = "not a member of the galaxy now, and may do the same again if the account \
                returns: <strong>gpub</strong>";
    assert!(later.contains(left), "{page}");
    // It does return, by a group, and is one who may again.
    assert!(t.agree_on("vwr", &page).await);
    t.regroup("team", &["vwr", "gpub"]).await;
    assert_eq!(told(&ask().await), TOKEN);
    let page = t.page("vwr", &board).await;
    let (now, later) = page.split_once("</ul>").unwrap();
    assert!(now.contains("<strong>gpub</strong>"), "{page}");
    assert!(!later.contains("gpub"), "{page}");
}

/// An account that is disabled may be enabled again, and nobody is asked then:
/// the page counts it among those who control the galaxy's space and says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disabled_member_is_counted_and_said_to_be_disabled() {
    let t = Team::start().await;
    let spaces = "/api/v1/galaxies/analytics/spaces";
    let board = t.space("gpub", spaces, "board").await;
    t.connect("vwr").await;
    let admin = "<li>The galaxy role <strong>admin</strong>: 1 person</li>";
    let page = t.page("vwr", &board).await;
    assert!(page.contains(admin), "{page}");
    let path = "/api/v1/users/gadm";
    let revision = t.hub.get("adm", path).await.json()["revision"].as_i64();
    let off = Some(serde_json::json!({"disabled": true}));
    let done = t
        .hub
        .change("adm", "PATCH", path, revision.unwrap(), off)
        .await;
    assert_eq!(done.outcome(), (200, None), "{}", done.json());
    let page = t.page("vwr", &board).await;
    let off = "<li>The galaxy role <strong>admin</strong>: 1 person, disabled now</li>";
    assert!(page.contains(off), "{page}");
    let owner = "<li>The galaxy role <strong>owner</strong>: 1 person</li>";
    assert!(page.contains(owner), "{page}");
}

/// The same holds for the Hub's administrators, for who has a rule of the
/// space, and for the owner of a space that belongs to a person.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disabled_administrator_rule_and_owner_are_told_as_disabled() {
    let t = Team::start().await;
    let board = t
        .space("gpub", "/api/v1/galaxies/analytics/spaces", "board")
        .await;
    let mine = t.space("gown", "/api/v1/spaces", "mine").await;
    let rules = serde_json::json!({"visibility": "all_users", "rules": [
        {"principal_kind": "user", "principal": "gpub", "role": "collaborator"},
    ]});
    let path = "/api/v1/spaces/mine/access";
    let done = t
        .hub
        .change("gown", "PUT", path, mine.revision, Some(rules))
        .await;
    assert_eq!(done.outcome(), (200, None), "{}", done.json());
    t.connect("vwr").await;
    let told = async |space: &model::Space| t.page("vwr", space).await;
    let (of_galaxy, of_person) = (told(&board).await, told(&mine).await);
    for page in [&of_galaxy, &of_person] {
        assert!(page.contains("administrators (2)"), "{page}");
        assert!(!page.contains("disabled now"), "{page}");
    }
    for name in ["adm2", "gpub", "gown"] {
        let path = format!("/api/v1/users/{name}");
        let revision = t.hub.get("adm", &path).await.json()["revision"].as_i64();
        let off = Some(serde_json::json!({"disabled": true}));
        let done = t
            .hub
            .change("adm", "PATCH", &path, revision.unwrap(), off)
            .await;
        assert_eq!(done.outcome(), (200, None), "{}", done.json());
    }
    let (of_galaxy, of_person) = (told(&board).await, told(&mine).await);
    for page in [&of_galaxy, &of_person] {
        let administrators = "administrators (2, 1 of them disabled now)";
        assert!(page.contains(administrators), "{page}");
    }
    let rule = "The space's own rules: 1 person: <strong>gpub</strong> (disabled now)</li>";
    assert!(of_galaxy.contains(rule), "{of_galaxy}");
    for words in [
        "by its owner, <strong>gown</strong> (disabled now), and by",
        "1 other person: <strong>gpub</strong> (disabled now).",
    ] {
        assert!(of_person.contains(words), "{words}: {of_person}");
    }
}

/// GX-62, DL-11: the permissions of the space role that a galaxy role gives
/// change, and the viewers are asked again; the members of a group change, and
/// they are not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_grant_ends_when_a_space_role_gives_more_in_the_galaxy() {
    let t = Team::start().await;
    let spaces = "/api/v1/galaxies/analytics/spaces";
    let board = t.space("gpub", spaces, "board").await;
    let looks = serde_json::json!(["space.open"]);
    let role = serde_json::json!({"kind": "space", "name": "helper", "permissions": looks});
    let helper = t.role(role).await;
    let role = serde_json::json!({
        "kind": "galaxy", "name": "helpers", "permissions": ["galaxy.open"], "space_role": helper,
    });
    let helpers = t.role(role).await;
    let body = serde_json::json!({"name": "crew", "members": ["gmem"]});
    let made = t.hub.post("adm", "/api/v1/groups", body).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    let path = "/api/v1/galaxies/analytics/members/group/crew";
    let body = Some(serde_json::json!({"role": helpers}));
    let done = t.hub.change("gown", "PUT", path, 0, body).await;
    assert_eq!(done.outcome(), (200, None), "{}", done.json());

    t.connect("vwr").await;
    let page = t.page("vwr", &board).await;
    assert!(!page.contains("helpers"), "{page}");
    assert!(t.agree_on("vwr", &page).await);
    let socket = t.unit(&board);
    let identity = t.identity("vwr", &board).await;
    let ask = async || t.ask(&socket, &identity).await;
    assert_eq!(told(&ask().await), TOKEN);
    let grant = t.grant("vwr", &board).await.unwrap().id;
    // Who is in a group asks nobody.
    t.regroup("crew", &["gmem", "pub-plain"]).await;
    assert_eq!(told(&ask().await), TOKEN);
    assert_eq!(t.grant("vwr", &board).await.unwrap().id, grant);

    let one = format!("/api/v1/roles/space/{helper}");
    for more in ["space.settings.edit", "space.secrets.edit", "space.deploy"] {
        let revision = t.hub.get("adm", &one).await.json()["revision"].as_i64();
        let body = serde_json::json!({"permissions": ["space.open", more]});
        let done = t
            .hub
            .change("adm", "PATCH", &one, revision.unwrap(), Some(body))
            .await;
        assert_eq!(done.outcome(), (200, None), "{}", done.json());
        assert_eq!(told(&ask().await), NEED, "{more}");
        assert_eq!(t.grant("vwr", &board).await, None, "{more}");
        let page = t.page("vwr", &board).await;
        let said = "<li>The galaxy role <strong>helpers</strong>: the members of 1 group: \
                    <strong>crew</strong></li>";
        assert!(page.contains(said), "{more}: {page}");
        assert!(t.agree_on("vwr", &page).await);
        assert_eq!(told(&ask().await), TOKEN);
    }
}

/// Whoever may change the settings or the secrets of a space controls its
/// code as who deploys does: named by a rule, on a galaxy's space and on a
/// person's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_page_names_who_changes_the_settings_or_the_secrets() {
    let t = Team::start().await;
    let mut roles = Vec::new();
    for (name, perm) in [
        ("setter", "space.settings.edit"),
        ("keeper", "space.secrets.edit"),
        ("reader", "space.logs.read"),
    ] {
        let perms = serde_json::json!(["space.open", perm]);
        let role = serde_json::json!({"kind": "space", "name": name, "permissions": perms});
        roles.push(t.role(role).await);
    }
    t.connect("adm").await;
    let spaces = "/api/v1/galaxies/analytics/spaces";
    for (who, at, name) in [
        ("gown", spaces, "board"),
        ("gown", "/api/v1/spaces", "desk"),
    ] {
        let space = t.space(who, at, name).await;
        let rules = serde_json::json!({"visibility": "private", "rules": [
            {"principal_kind": "user", "principal": "pub-plain", "role": roles[0]},
            {"principal_kind": "group", "principal": "team", "role": roles[1]},
            {"principal_kind": "user", "principal": "mgr", "role": roles[2]},
        ]});
        let path = format!("/api/v1/spaces/{name}/access");
        let done = t
            .hub
            .change(who, "PUT", &path, space.revision, Some(rules))
            .await;
        assert_eq!(done.outcome(), (200, None), "{}", done.json());
        let page = t.page("adm", &space).await;
        assert!(page.contains("deploy or change its settings or secrets"));
        assert!(page.contains("1 group: <strong>team</strong>"), "{page}");
        assert!(page.contains("<strong>pub-plain</strong>"), "{page}");
        assert!(!page.contains("<strong>mgr</strong>"), "{page}");
        let again = "asked again when the space gets another owner";
        let not = "not asked again when the rules of the space, a role or the members of a group";
        if name == "desk" {
            assert!(page.contains(again) && page.contains(not), "{page}");
        }
    }
}

/// A form that does not say who controlled the space on the page that was
/// read is not an agreement, for a galaxy's space and for a person's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_form_without_the_controllers_is_no_agreement() {
    let t = Team::start().await;
    let spaces = "/api/v1/galaxies/analytics/spaces";
    t.connect("adm").await;
    for (at, name) in [(spaces, "board"), ("/api/v1/spaces", "desk")] {
        let space = t.space("gpub", at, name).await;
        let page = t.page("adm", &space).await;
        let form = answer_of(&page, "agree");
        let fields = form.split('&').filter(|f| !f.starts_with("control="));
        let less = fields.collect::<Vec<_>>().join("&");
        assert_ne!(less, form);
        for form in [less.clone(), format!("control=&{less}")] {
            let (status, body, to) = t.browse("adm", "/auth/consent", Some(form)).await;
            assert_eq!(status, 303, "{body}");
            assert!(to.starts_with("/auth/connect?"), "{name}: {to}");
            assert_eq!(t.grant("adm", &space).await, None, "{name}");
        }
        assert!(t.agree_on("adm", &page).await);
    }
}

/// The viewer signs out, is disabled or may not open the space any more while
/// the service makes the token: it is not given.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_viewer_who_is_gone_while_the_token_is_made_gets_none() {
    use openseat_store::repo::SessionRepo;
    let t = Team::start().await;
    let store = &t.hub.app.store;
    let spaces = "/api/v1/galaxies/analytics/spaces";
    let board = t.space("gpub", spaces, "board").await;
    let finance = t.space("adm2", "/api/v1/galaxies/finance/spaces", "ingest");
    let finance = finance.await;
    let rules = |who: &str| {
        serde_json::json!({"visibility": "private", "rules": [
            {"principal_kind": "user", "principal": who, "role": "viewer"},
        ]})
    };
    let open_to = async |who: &str| {
        let revision = t.stored("ingest").await.revision;
        let path = "/api/v1/spaces/ingest/access";
        let body = Some(rules(who));
        let done = t.hub.change("adm2", "PUT", path, revision, body).await;
        assert_eq!(done.outcome(), (200, None), "{}", done.json());
    };
    open_to("vwr").await;
    let connection = t.connect("vwr").await;
    let vwr = t.hub.id_of("vwr").await;
    for (how, space) in [
        ("signed out", &board),
        ("ended", &board),
        ("no access", &finance),
        ("disabled", &board),
    ] {
        t.agree("vwr", space).await;
        let socket = t.unit(space);
        let mut old = store
            .connection_by_id(connection.id)
            .await
            .unwrap()
            .unwrap();
        old.tokens.access_expires_at = Some(now() + 1000);
        store.put_connection(&old).await.unwrap();
        let refreshes = t.si.with(|s| {
            s.refresh_delay_ms = 2000;
            s.refreshes
        });
        let lasts = if how == "ended" { 1500 } else { HOUR };
        let identity = t.identity_for("vwr", space, lasts).await;
        let (answer, ()) = tokio::join!(t.ask(&socket, &identity), async {
            tokio::time::sleep(std::time::Duration::from_millis(700)).await;
            match how {
                "ended" => {}
                "signed out" => {
                    for session in store.sessions_of_user(vwr).await.unwrap() {
                        store.delete_session(session.id).await.unwrap();
                    }
                }
                "no access" => open_to("pub-plain").await,
                _ => {
                    let path = "/api/v1/users/vwr";
                    let user = t.hub.get("adm", path).await.json();
                    let body = Some(serde_json::json!({"disabled": true}));
                    let revision = user["revision"].as_i64().unwrap();
                    let done = t.hub.change("adm", "PATCH", path, revision, body).await;
                    assert_eq!(done.outcome(), (200, None), "{}", done.json());
                }
            }
        });
        t.si.with(|s| s.refresh_delay_ms = 0);
        assert_eq!(t.si.with(|s| s.refreshes), refreshes + 1, "{how}");
        let want = (403, "integration.identity_invalid");
        assert_eq!(told(&answer), want, "{how}: {}", answer.1);
        assert!(answer.1.get("access_token").is_none(), "{how}");
    }
}

/// The control of the galaxy changes, or the attachment ends, while the
/// service makes the token: it is not given, and the grant is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_ends_a_grant_while_its_token_is_made_keeps_the_token() {
    let t = Team::start().await;
    let spaces = "/api/v1/galaxies/analytics/spaces";
    let board = t.space("gpub", spaces, "board").await;
    let mut connection = t.connect("vwr").await;
    let socket = t.unit(&board);
    let identity = t.identity("vwr", &board).await;
    for how in ["member", "detach", "move"] {
        t.agree("vwr", &board).await;
        // The token of the connection is at its end: the next one waits for
        // the service.
        connection = {
            let mut old = t
                .hub
                .app
                .store
                .connection_by_id(connection.id)
                .await
                .unwrap()
                .unwrap();
            old.tokens.access_expires_at = Some(now() + 1000);
            t.hub.app.store.put_connection(&old).await.unwrap();
            old
        };
        // Storing the connection again ends no agreement by itself.
        assert!(t.grant("vwr", &board).await.is_some(), "{how}");
        let refreshes = t.si.with(|s| {
            s.refresh_delay_ms = 2000;
            s.refreshes
        });
        let (answer, ()) = tokio::join!(t.ask(&socket, &identity), async {
            tokio::time::sleep(std::time::Duration::from_millis(700)).await;
            match how {
                "member" => t.join("gown", "analytics", "pub-plain", "member").await,
                "detach" => {
                    let path = "/api/v1/spaces/board/integrations/o2";
                    let token = t.hub.token("gpub");
                    let done = t.hub.send(token, "DELETE", path, None, None).await;
                    assert_eq!(done.status, 204);
                }
                _ => {
                    let path = "/api/v1/galaxies/analytics/spaces/board/offer";
                    let body = Some(serde_json::json!({"to_user": "pub-plain"}));
                    let token = t.hub.token("gown");
                    let done = t.hub.send(token, "PUT", path, None, body).await;
                    assert!(done.status.is_success(), "{}", done.json());
                    let path = "/api/v1/spaces/board/accept";
                    let done = t.hub.post("pub-plain", path, serde_json::json!({})).await;
                    assert_eq!(done.outcome(), (200, None), "{}", done.json());
                }
            }
        });
        t.si.with(|s| s.refresh_delay_ms = 0);
        assert_eq!(t.si.with(|s| s.refreshes), refreshes + 1, "{how}");
        // The account it moved to lets nobody in: the viewer opens it no more.
        let gone = (403, "integration.identity_invalid");
        let want = if how == "move" { gone } else { NEED };
        assert_eq!(told(&answer), want, "{how}: {}", answer.1);
        assert!(answer.1.get("access_token").is_none(), "{how}");
        assert_eq!(t.grant("vwr", &board).await, None, "{how}");
        if how == "detach" {
            t.attach("gpub", "board").await;
        }
    }
}

/// A space that moves gives tokens again under its new owner, and what was
/// agreed under the one before counts no more, nor does a page read then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_space_that_moved_asks_its_viewers_again() {
    let t = Team::start().await;
    let desk = t.space("gpub", "/api/v1/spaces", "desk").await;
    let revision = t.stored("desk").await.revision;
    let body = Some(serde_json::json!({"self_access": true}));
    let path = "/api/v1/spaces/desk";
    let on = t.hub.change("gpub", "PATCH", path, revision, body).await;
    assert_eq!(on.outcome(), (200, None), "{}", on.json());
    // An administrator opens the space whoever owns it.
    t.connect("adm").await;
    let socket = t.unit(&desk);
    let identity = t.identity("adm", &desk).await;
    let ask = async || t.ask(&socket, &identity).await;
    let personal = t.page("adm", &desk).await;
    assert!(personal.contains("its owner, <strong>gpub</strong>"));
    assert!(t.agree_on("adm", &personal).await);
    assert_eq!(told(&ask().await), TOKEN);
    let (status, _) = asked_on_socket(&socket, "GET /v1/space").await;
    assert_eq!(status, 200);

    let adopt = "/api/v1/galaxies/analytics/spaces/desk/adopt";
    let moved = t.hub.post("gpub", adopt, serde_json::json!({})).await;
    assert_eq!(moved.outcome(), (200, None), "{}", moved.json());
    assert_eq!(t.grant("adm", &desk).await, None);
    assert_eq!(told(&ask().await), NEED);
    assert!(!t.agree_on("adm", &personal).await);
    assert_eq!(t.grant("adm", &desk).await, None);
    let (status, body) = asked_on_socket(&socket, "GET /v1/space").await;
    assert_eq!(told(&(status, body)), (403, "hub.self_access_off"));
    let of_galaxy = t.page("adm", &desk).await;
    assert!(t.agree_on("adm", &of_galaxy).await);
    assert_eq!(told(&ask().await), TOKEN);

    let offer = "/api/v1/galaxies/analytics/spaces/desk/offer";
    let to = Some(serde_json::json!({"to_user": "pub-plain"}));
    let token = t.hub.token("gown");
    let made = t.hub.send(token, "PUT", offer, None, to).await;
    assert!(made.status.is_success(), "{}", made.json());
    let accept = "/api/v1/spaces/desk/accept";
    let moved = t.hub.post("pub-plain", accept, serde_json::json!({})).await;
    assert_eq!(moved.outcome(), (200, None), "{}", moved.json());
    assert_eq!(t.grant("adm", &desk).await, None);
    assert_eq!(told(&ask().await), NEED);
    // Neither the galaxy's page nor that of the first owner counts.
    for old in [&of_galaxy, &personal] {
        assert!(!t.agree_on("adm", old).await);
        assert_eq!(t.grant("adm", &desk).await, None);
    }
    let page = t.page("adm", &desk).await;
    assert!(page.contains("its owner, <strong>pub-plain</strong>"));
    assert!(t.agree_on("adm", &page).await);
    assert_eq!(told(&ask().await), TOKEN);
}

/// Who may not open a galaxy's space is told on the consent page what is told
/// of a space that is not there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_consent_page_tells_a_stranger_of_no_space() {
    let t = Team::start().await;
    let spaces = "/api/v1/galaxies/analytics/spaces";
    let board = t.space("gpub", spaces, "board").await;
    let nowhere = openseat_types::id::SpaceId::new();
    let mut answers = Vec::new();
    for id in [board.id, nowhere] {
        let path = format!("/auth/connect?space={id}&integration=o2");
        let form = format!("space={id}&integration=o2&decision=agree");
        for (path, form) in [(path.as_str(), None), ("/auth/consent", Some(form))] {
            let (status, body, _) = t.browse("pub-plain", path, form).await;
            assert_eq!(status, 404, "{body}");
            assert!(!body.contains("analytics"), "{body}");
            answers.push(body.contains("There is no space you may open at this address."));
        }
    }
    assert_eq!(answers, [true; 4]);
}

/// GX-19: a galaxy has no account of its own, so a job of it gets no owner's
/// token, also not from an attachment that should not be there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_galaxys_space_gets_no_owners_token() {
    use openseat_store::testing_galaxies as raw;
    let f = fixture().await;
    let store = &f.app.store;
    connect(&f, &f.app.integrations, f.admin, "s1").await;
    let (space, sockets, _) = owner_job(&f, 1).await;
    let ask = async || on_socket(&sockets[0], "/v1/integrations/o2/token", "{}").await;
    assert_eq!(told(&ask().await), TOKEN);
    let analytics = openseat_types::id::GalaxyId::new();
    raw::insert_galaxy(store, analytics, "analytics")
        .await
        .unwrap();
    // The space moves while the service makes the owner's token: it is not
    // given.
    let connection = store.connection(f.admin, f.o2.id).await.unwrap();
    let mut old = connection.unwrap();
    old.tokens.access_expires_at = Some(now() + 1000);
    store.put_connection(&old).await.unwrap();
    f.si.with(|s| s.refresh_delay_ms = 2000);
    let (answer, ()) = tokio::join!(ask(), async {
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        raw::give_to_galaxy(store, space.id, analytics)
            .await
            .unwrap();
    });
    assert_eq!(f.si.with(|s| s.refreshes), 1);
    assert_eq!(told(&answer), NOT_ATTACHED, "{}", answer.1);
    let refused = ask().await;
    assert_eq!(told(&refused), NOT_ATTACHED, "{}", refused.1);
}

/// GX-21: a run that a galaxy's space starts itself names no account; one of a
/// personal space names its owner, as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_the_space_starts_names_nobody() {
    use openseat_store::repo::RunRepo;
    use openseat_store::testing_galaxies as raw;
    use openseat_types::api::hub_socket::AttachedAs;
    let f = fixture().await;
    let store = &f.app.store;
    let (space, sockets, _) = bound_space(&f, model::SpaceKind::Job, AttachedAs::Viewer, 1).await;
    store.set_self_access(space.id, true, now()).await.unwrap();
    let start = async || {
        let (status, body) = asked_on_socket(&sockets[0], "POST /v1/space/runs").await;
        assert_eq!(status, 201, "{body}");
        assert_eq!(body["trigger"], "self", "{body}");
        let run = store.run(body["id"].as_str().unwrap().parse().unwrap());
        (body["requested_by"].clone(), run.await.unwrap().unwrap())
    };
    let (named, run) = start().await;
    assert_eq!((named, run.requested_by), ("admin".into(), Some(f.admin)));
    let analytics = openseat_types::id::GalaxyId::new();
    raw::insert_galaxy(store, analytics, "analytics")
        .await
        .unwrap();
    raw::give_to_galaxy(store, space.id, analytics)
        .await
        .unwrap();
    f.app.deployer.cancel_run(run.id, None).await.ok();
    let (named, run) = start().await;
    assert_eq!((named, run.requested_by), (serde_json::Value::Null, None));
    // The space reads itself, with its galaxy as the owner.
    let (status, body) = asked_on_socket(&sockets[0], "GET /v1/space").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["owner"], "galaxy:analytics", "{body}");
    assert!(body["owner_approval"].is_null(), "{body}");
}

/// A deployment from the space's Git source brings an uploaded program only
/// with a token that covers it, as a deployment of a bundle does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deployment_from_source_brings_a_program_only_by_the_right_of_its_token() {
    use serde_json::json;
    let f = fixture_in("mode = \"subdomain\"\ndomain = \"apps.test\"\n[rust]\nallow_binary = true")
        .await;
    let (gh, _) = github(&f).await;
    connect_to(&f, &f.app.integrations, &gh, f.admin, "s1").await;
    let commit = standin::sha("program");
    let project = "schema_version = 1\n[space]\nname = \"sales\"\ntype = \"rust\"\n\
                   [runtime]\nbinary = \"dist/hello\"\n";
    f.si.with(|s| {
        let files = [
            ("openseat.toml", project.as_bytes()),
            ("dist/hello", b"#!/bin/sh\n"),
        ];
        s.branches
            .insert(("acme/app".into(), "main".into()), commit.clone());
        s.archives
            .insert(commit.clone(), standin::tarball("top", &files));
    });
    let space = json!({"name": "sales", "type": "rust"});
    let (status, said) = as_admin(&f, "POST", "/api/v1/spaces", Some(space)).await;
    assert_eq!(status, 201, "{said}");
    let source = json!({"integration": "gh", "repository": "acme/app", "ref": "main",
        "path": "."});
    let path = "/api/v1/spaces/sales/source";
    let (status, said) = as_admin(&f, "PUT", path, Some(source)).await;
    assert_eq!(status, 200, "{said}");
    // As it is stored.
    let source = json!({"integration": "gh", "repository": "acme/app", "ref": "main",
        "path": said["path"]});

    let deploy = async |entries: &[&str]| {
        let body = json!({"label": "entries", "scopes": entries});
        let (status, said) = as_admin(&f, "POST", "/api/v1/tokens", Some(body)).await;
        assert_eq!(status, 201, "{said}");
        let token = said["value"].as_str().unwrap().to_owned();
        let body = json!({"from_source": source});
        let path = "/api/v1/spaces/sales/deployments";
        by_token(&f, &token, "POST", path, Some(body)).await
    };
    let (status, said) = deploy(&["space.deploy:sales"]).await;
    assert_eq!(status, 403, "{said}");
    assert_eq!(said["code"], "binary.not_allowed", "{said}");
    let message = said["message"].as_str().unwrap();
    assert!(
        message.contains("the token of this request does not cover `space.deploy_binary`"),
        "{message}"
    );
    let (status, said) = deploy(&["space.deploy:sales", "space.deploy_binary:sales"]).await;
    assert_eq!(status, 202, "{said}");
}
