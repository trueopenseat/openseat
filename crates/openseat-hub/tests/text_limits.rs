//! Stage 5, piece 5.1-C1 (C39), on SQLite: text that PostgreSQL would
//! refuse is refused where it comes in, before it reaches the database,
//! with the same answer on both databases. What a database already holds
//! is still read and served.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use openseat_hub::api::{self, Ctx};
use openseat_hub::startup;
use openseat_hub::state::App;
use openseat_store::model::ServerRole;
use openseat_store::model::User;
use openseat_store::repo::{SpaceRepo, TokenRepo, UserRepo};
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::config::HubConfig;
use openseat_types::id::UserId;
use std::net::IpAddr;
use std::sync::Arc;
use tower::ServiceExt;

const PASSWORD: &str = "a password of the test";

struct Fixture {
    _dir: tempfile::TempDir,
    app: Arc<App>,
    router: axum::Router,
    admin: String,
}

/// The tests store a secret, which a `process` Hub takes only with
/// `allow_unprotected`.
fn config(dir: &std::path::Path) -> HubConfig {
    HubConfig::parse(&format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8443\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
         [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\n\
         [safeguards]\nallow_unprotected = true\n",
        dir.display(),
    ))
    .unwrap()
}

async fn fixture() -> Fixture {
    let dir = tempfile::Builder::new()
        .prefix("osh")
        .tempdir_in("/tmp")
        .unwrap();
    let app = startup::build(config(dir.path()), None).await.unwrap();
    startup::recover(&app).await.unwrap();
    let client: IpAddr = [127, 0, 0, 1].into();
    let otp = app.auth.init_admin("admin", None).await.unwrap().password;
    let mut request = TokenRequest {
        username: "admin".to_owned(),
        password: otp,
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
    let admin = app
        .auth
        .exchange_password(&request, client)
        .await
        .unwrap()
        .token;
    Fixture {
        router: api::router(Arc::clone(&app)),
        app,
        admin,
        _dir: dir,
    }
}

struct Answer {
    status: StatusCode,
    body: serde_json::Value,
}

impl Answer {
    fn code(&self) -> &str {
        self.body["code"].as_str().unwrap_or("")
    }

    #[track_caller]
    fn refused_as_invalid(&self, what: &str) {
        assert_eq!(
            self.status,
            StatusCode::BAD_REQUEST,
            "{what}: {}",
            self.body
        );
        assert_eq!(self.code(), "request.invalid", "{what}: {}", self.body);
    }
}

async fn send(fixture: &Fixture, method: &str, path: &str, body: Option<String>) -> Answer {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {}", fixture.admin));
    if body.is_some() {
        request = request.header(header::CONTENT_TYPE, "application/json");
    }
    let mut request = request
        .body(body.map(Body::from).unwrap_or_else(Body::empty))
        .unwrap();
    request.extensions_mut().insert(Ctx {
        request_id: "test-request".to_owned(),
        client: [127, 0, 0, 1].into(),
        https: false,
    });
    let response = fixture.router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Answer {
        status,
        body: serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    }
}

/// 1025 bytes, and a short text with U+0000, as JSON strings.
fn long_and_nul(prefix: &str) -> [(String, String); 2] {
    [
        (
            format!("{prefix}{}", "a".repeat(1025 - prefix.len())),
            "1025 bytes".to_owned(),
        ),
        (format!("{prefix}\u{0}x"), "U+0000".to_owned()),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_user_name_of_1025_bytes_or_with_a_nul_is_refused_and_nothing_stored() {
    let fixture = fixture().await;
    let before = fixture.app.store.list_users().await.unwrap().len();
    for (name, what) in long_and_nul("ada") {
        let body = serde_json::json!({ "name": name, "role": "viewer" }).to_string();
        send(&fixture, "POST", "/api/v1/users", Some(body))
            .await
            .refused_as_invalid(&what);
        assert!(
            fixture
                .app
                .store
                .user_by_name(&name)
                .await
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(fixture.app.store.list_users().await.unwrap().len(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_name_of_1025_bytes_or_with_a_nul_is_refused_and_nothing_stored() {
    let fixture = fixture().await;
    for (name, what) in long_and_nul("sales") {
        let body = serde_json::json!({ "name": name }).to_string();
        send(&fixture, "POST", "/api/v1/spaces", Some(body))
            .await
            .refused_as_invalid(&what);
        assert!(
            fixture
                .app
                .store
                .space_by_name(&name)
                .await
                .unwrap()
                .is_none()
        );
    }
    // A title, which is not indexed, may not hold U+0000 either.
    let body = serde_json::json!({ "name": "sales", "title": "Q\u{0}1" }).to_string();
    send(&fixture, "POST", "/api/v1/spaces", Some(body))
        .await
        .refused_as_invalid("a title with U+0000");
    assert!(
        fixture
            .app
            .store
            .space_by_name("sales")
            .await
            .unwrap()
            .is_none()
    );
    assert!(fixture.app.store.list_spaces().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_secret_name_of_1025_bytes_or_with_a_nul_is_refused_and_nothing_stored() {
    let fixture = fixture().await;
    let made = send(
        &fixture,
        "POST",
        "/api/v1/spaces",
        Some(r#"{"name":"sales"}"#.to_owned()),
    )
    .await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    let value = r#"{"value":"v"}"#.to_owned();
    // In the path: 1025 bytes of a well-formed name, and an encoded NUL.
    let long = "A".repeat(1025);
    for (name, what) in [(long.as_str(), "1025 bytes"), ("API%00KEY", "U+0000")] {
        send(
            &fixture,
            "PUT",
            &format!("/api/v1/spaces/sales/secrets/{name}"),
            Some(value.clone()),
        )
        .await
        .refused_as_invalid(what);
    }
    // In a batch: the same, as JSON.
    for (name, what) in long_and_nul("API") {
        let body = serde_json::json!({ "set": { name: "v" } }).to_string();
        send(&fixture, "PUT", "/api/v1/spaces/sales/secrets", Some(body))
            .await
            .refused_as_invalid(&what);
    }
    let listed = send(&fixture, "GET", "/api/v1/spaces/sales/secrets", None).await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.body);
    assert!(!listed.body.to_string().contains("AAAA"), "{}", listed.body);
    assert!(!listed.body.to_string().contains("API"), "{}", listed.body);
    // A name of 1024 bytes is a name like any other.
    let at_limit = "A".repeat(1024);
    let set = send(
        &fixture,
        "PUT",
        &format!("/api/v1/spaces/sales/secrets/{at_limit}"),
        Some(value),
    )
    .await;
    assert!(set.status.is_success(), "{}", set.body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sign_in_name_with_a_nul_is_a_wrong_name_and_no_attempt_is_stored() {
    let fixture = fixture().await;
    let client: IpAddr = [127, 0, 0, 1].into();
    let request = TokenRequest {
        username: "admin\u{0}".to_owned(),
        password: PASSWORD.to_owned(),
        label: "test".to_owned(),
        admin: false,
        provider: None,
    };
    let e = fixture
        .app
        .auth
        .exchange_password(&request, client)
        .await
        .unwrap_err();
    assert_eq!(e.code.as_str(), "auth.invalid_credentials", "{}", e.message);
    let counted = openseat_auth::limit::counted_addr(client);
    assert!(
        fixture
            .app
            .store
            .login_attempt("admin\u{0}", counted)
            .await
            .unwrap()
            .is_none()
    );
    // Through the API the body itself is refused.
    let body = serde_json::json!({
        "username": "admin\u{0}", "password": PASSWORD, "label": "t",
    })
    .to_string();
    send(&fixture, "POST", "/api/v1/auth/token", Some(body))
        .await
        .refused_as_invalid("a sign-in name with U+0000");
}

/// A row an installation already holds is read and served as before,
/// whatever it holds: only new writes are refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_the_database_already_holds_is_still_served() {
    let fixture = fixture().await;
    let now = fixture.app.now();
    let held = User {
        id: UserId::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        name: format!("old\u{0}{}", "a".repeat(1100)),
        email: None,
        role: ServerRole::Viewer,
        password_hash: None,
        must_change_password: false,
        otp_expires_at: None,
        disabled: false,
        mail_off: false,
        email_verified: false,
    };
    fixture.app.store.insert_user(&held).await.unwrap();
    let listed = send(&fixture, "GET", "/api/v1/users", None).await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.body);
    let names: Vec<&str> = listed.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|u| u["name"].as_str())
        .collect();
    assert!(names.contains(&held.name.as_str()), "{names:?}");
}
