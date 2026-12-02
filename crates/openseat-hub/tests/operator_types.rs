//! Operator content types inside the test process: the Hub is built from
//! a configuration, its routes are asked directly, and nothing is
//! deployed. The check's child process is the real `openseat-hub` binary.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use openseat_hub::api::{self, Ctx};
use openseat_hub::eval_child::Checker;
use openseat_hub::startup;
use openseat_hub::state::App;
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::config::HubConfig;
use std::net::IpAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tower::ServiceExt;

const PASSWORD: &str = "a password of the test";

fn flask_star() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/flask/flask.star");
    std::fs::read_to_string(path).unwrap()
}

struct Fixture {
    dir: tempfile::TempDir,
    /// The directory of content types. Not under `/tmp`, which every
    /// user of the host may write: the Hub refuses a directory of types
    /// below such a directory.
    types: tempfile::TempDir,
    app: Arc<App>,
    router: axum::Router,
    admin: String,
}

impl Fixture {
    fn types(&self) -> PathBuf {
        self.types.path().to_path_buf()
    }
}

fn config(dir: &Path, types: &Path) -> HubConfig {
    HubConfig::parse(&format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8443\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [content_types]\ndir = \"{1}\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
         [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n",
        dir.display(),
        types.display(),
    ))
    .unwrap()
}

async fn token_for(app: &App, otp: &str, admin: bool) -> String {
    let client: IpAddr = [127, 0, 0, 1].into();
    let mut request = TokenRequest {
        username: "admin".to_owned(),
        password: otp.to_owned(),
        label: "test".to_owned(),
        admin,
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
    app.auth
        .exchange_password(&request, client)
        .await
        .unwrap()
        .token
}

/// A Hub whose directory of content types is prepared by `before`.
async fn fixture(before: impl FnOnce(&Path)) -> Fixture {
    let dir = tempfile::Builder::new()
        .prefix("osh")
        .tempdir_in("/tmp")
        .unwrap();
    let holder = tempfile::Builder::new()
        .prefix("types")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .unwrap();
    let types = holder.path().to_path_buf();
    std::fs::set_permissions(&types, std::fs::Permissions::from_mode(0o755)).unwrap();
    before(&types);
    let mut app = startup::build(config(dir.path(), &types), None)
        .await
        .unwrap();
    // This process is the test program; the child of a check is the Hub's.
    Arc::get_mut(&mut app)
        .expect("nothing else holds the Hub's state yet")
        .checker = Checker::new(env!("CARGO_BIN_EXE_openseat-hub"));
    let otp = app.auth.init_admin("admin", None).await.unwrap().password;
    let admin = token_for(&app, &otp, true).await;
    Fixture {
        router: api::router(Arc::clone(&app)),
        app,
        admin,
        dir,
        types: holder,
    }
}

async fn send(
    fixture: &Fixture,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let body = match body {
        Some(body) => {
            request = request.header("content-type", "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let mut request = request.body(body).unwrap();
    request.extensions_mut().insert(Ctx {
        request_id: "test-request".to_owned(),
        client: [127, 0, 0, 1].into(),
        https: false,
    });
    let response = fixture.router.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (parts.status, value)
}

async fn reload(fixture: &Fixture) -> (StatusCode, serde_json::Value) {
    send(
        fixture,
        "POST",
        "/api/v1/content-types/reload",
        Some(&fixture.admin),
        None,
    )
    .await
}

fn names(list: &serde_json::Value) -> Vec<String> {
    list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_definition_in_the_directory_is_loaded_when_the_hub_starts() {
    let fixture = fixture(|types| {
        std::fs::write(types.join("flask.star"), flask_star()).unwrap();
        std::fs::write(types.join("notes.txt"), "not a definition").unwrap();
    })
    .await;
    let (status, list) = send(
        &fixture,
        "GET",
        "/api/v1/content-types",
        Some(&fixture.admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(names(&list).contains(&"flask".to_owned()), "{list}");
    assert_eq!(names(&list).len(), 11);
    assert!(list.get("skipped").is_none(), "{list}");
    let info = fixture.app.registry.get("flask").unwrap();
    assert_eq!(info.file, "flask.star");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reload_replaces_the_set_and_answers_with_every_file() {
    let fixture = fixture(|_| {}).await;
    let (status, empty) = reload(&fixture).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty["items"].as_array().unwrap().len(), 0);

    std::fs::write(fixture.types().join("flask.star"), flask_star()).unwrap();
    std::fs::write(fixture.types().join("broken.star"), "def (").unwrap();
    let (_, answer) = reload(&fixture).await;
    assert_eq!(
        answer,
        serde_json::json!({"items": [
            {"file": "broken.star", "result": "skipped",
             "error": answer["items"][0]["error"], "line": 1},
            {"file": "flask.star", "result": "loaded", "type": "flask"}
        ]})
    );
    assert!(fixture.app.registry.get("flask").is_some());
    let (_, list) = send(
        &fixture,
        "GET",
        "/api/v1/content-types",
        Some(&fixture.admin),
        None,
    )
    .await;
    assert_eq!(list["skipped"][0]["file"], "broken.star");

    let (_, again) = reload(&fixture).await;
    assert_eq!(again["items"][1]["result"], "unchanged");

    std::fs::remove_file(fixture.types().join("flask.star")).unwrap();
    std::fs::remove_file(fixture.types().join("broken.star")).unwrap();
    let (_, gone) = reload(&fixture).await;
    assert_eq!(
        gone,
        serde_json::json!({"items": [
            {"file": "flask.star", "result": "removed", "type": "flask"}
        ]})
    );
    assert!(fixture.app.registry.get("flask").is_none());
    assert_eq!(fixture.app.registry.list().len(), 10);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_directory_that_others_can_write_is_not_used_and_the_earlier_set_stays() {
    let fixture = fixture(|types| {
        std::fs::write(types.join("flask.star"), flask_star()).unwrap();
    })
    .await;
    assert!(fixture.app.registry.get("flask").is_some());
    // The directory is opened to every user of the host, and a file is
    // changed in it.
    std::fs::set_permissions(fixture.types(), std::fs::Permissions::from_mode(0o777)).unwrap();
    std::fs::write(
        fixture.types().join("flask.star"),
        flask_star().replace("1.0.0", "6.6.6"),
    )
    .unwrap();
    let (status, answer) = send(
        &fixture,
        "POST",
        "/api/v1/content-types/reload",
        Some(&fixture.admin),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let items = answer["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{answer}");
    assert_eq!(items[0]["result"], "skipped");
    let why = items[0]["error"].as_str().unwrap();
    assert!(why.contains("is not used"), "{why}");
    assert!(why.contains("Nothing was changed"), "{why}");
    assert_eq!(
        fixture
            .app
            .registry
            .get("flask")
            .unwrap()
            .definition_version,
        "1.0.0"
    );

    // A file that others can write, in a directory that is in order.
    std::fs::set_permissions(fixture.types(), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(
        fixture.types().join("flask.star"),
        std::fs::Permissions::from_mode(0o666),
    )
    .unwrap();
    let (_, answer) = send(
        &fixture,
        "POST",
        "/api/v1/content-types/reload",
        Some(&fixture.admin),
        None,
    )
    .await;
    assert_eq!(answer["items"][0]["result"], "skipped", "{answer}");
    assert_eq!(answer["items"][0]["type"], "flask");
    assert_eq!(
        fixture
            .app
            .registry
            .get("flask")
            .unwrap()
            .definition_version,
        "1.0.0"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_runs_in_the_hub_s_own_program_and_installs_nothing() {
    let fixture = fixture(|_| {}).await;
    let (status, result) = send(
        &fixture,
        "POST",
        "/api/v1/content-types/check",
        Some(&fixture.admin),
        Some(serde_json::json!({"source": flask_star(), "file": "flask.star"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["errors"], serde_json::json!([]));
    assert_eq!(result["declaration"]["name"], "flask");
    assert!(fixture.app.registry.get("flask").is_none());

    let (_, wrong) = send(
        &fixture,
        "POST",
        "/api/v1/content-types/check",
        Some(&fixture.admin),
        Some(serde_json::json!({"source": "x = 1\ndef detect(:\n"})),
    )
    .await;
    assert_eq!(wrong["errors"][0]["line"], 2, "{wrong}");

    // A built-in name is said before the file is installed.
    let (_, taken) = send(
        &fixture,
        "POST",
        "/api/v1/content-types/check",
        Some(&fixture.admin),
        Some(serde_json::json!({
            "source": flask_star().replace("name = \"flask\"", "name = \"quarto\"")
        })),
    )
    .await;
    assert!(
        taken["errors"][0]["message"]
            .as_str()
            .unwrap()
            .contains("built-in type"),
        "{taken}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn check_and_reload_need_a_credential_and_refuse_an_unknown_field() {
    let fixture = fixture(|_| {}).await;
    for path in [
        "/api/v1/content-types/check",
        "/api/v1/content-types/reload",
    ] {
        let (status, _) = send(
            &fixture,
            "POST",
            path,
            None,
            Some(serde_json::json!({"source": "x"})),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
    }
    let (status, body) = send(
        &fixture,
        "POST",
        "/api/v1/content-types/check",
        Some(&fixture.admin),
        Some(serde_json::json!({"source": "x", "install": true})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], "request.invalid");
}
