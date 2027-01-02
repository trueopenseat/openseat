//! Operator content types inside the test process: the Hub is built from
//! a configuration, its routes are asked directly, and nothing is
//! deployed. The check's child process is the real `openseat-hub` binary.

#[path = "common/types_dir.rs"]
mod types_dir;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use openseat_content::{DefinitionSource, Platform, Registry, SpaceInfo};
use openseat_hub::api::{self, Ctx};
use openseat_hub::eval_child::Checker;
use openseat_hub::startup;
use openseat_hub::state::App;
use openseat_types::ErrorCode;
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::api::content_types::{DetectFile, DetectRequest};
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

fn config(dir: &Path, types: &Path, eval_timeout: &str) -> HubConfig {
    HubConfig::parse(&format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8443\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [content_types]\ndir = \"{1}\"\neval_timeout = \"{eval_timeout}\"\n\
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
    app.auth
        .exchange_password(&request, client)
        .await
        .unwrap()
        .token
}

/// A Hub whose directory of content types is prepared by `before`.
async fn fixture(before: impl FnOnce(&Path)) -> Fixture {
    fixture_within("2s", before).await
}

/// As [`fixture`], with another `content_types.eval_timeout` than the
/// default.
async fn fixture_within(eval_timeout: &str, before: impl FnOnce(&Path)) -> Fixture {
    let dir = tempfile::Builder::new()
        .prefix("osh")
        .tempdir_in("/tmp")
        .unwrap();
    let holder = types_dir::new();
    let types = holder.path().to_path_buf();
    std::fs::set_permissions(&types, std::fs::Permissions::from_mode(0o755)).unwrap();
    before(&types);
    // This process is the test program; the child of a check is the Hub's.
    let app = startup::build_with(
        config(dir.path(), &types, eval_timeout),
        None,
        Arc::new(openseat_auth::SystemClock),
        Checker::new(env!("CARGO_BIN_EXE_openseat-hub")),
    )
    .await
    .unwrap();
    // What `before` put into the directory is loaded now: at the start
    // above, the child was this test program, which is no Hub. That a
    // Hub loads its directory when it starts is shown with the real
    // program, in `e2e_operator_types.rs`.
    openseat_hub::content_dir::load(&app).await.unwrap();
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
async fn a_definition_in_the_directory_is_loaded_and_listed() {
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
    assert_eq!(names(&list).len(), 15);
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
    assert_eq!(fixture.app.registry.list().len(), 14);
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

/// A token of the administrator's without the `admin` scope: its holder
/// reads and deploys, and administers nothing.
async fn plain_token(fixture: &Fixture) -> String {
    fixture
        .app
        .auth
        .exchange_password(
            &TokenRequest {
                username: "admin".to_owned(),
                password: PASSWORD.to_owned(),
                label: "plain".to_owned(),
                admin: false,
                provider: None,
            },
            [127, 0, 0, 1].into(),
        )
        .await
        .unwrap()
        .token
}

#[tokio::test(flavor = "multi_thread")]
async fn the_list_names_files_and_their_errors_to_administrators_only() {
    let fixture = fixture(|types| {
        std::fs::write(types.join("flask.star"), flask_star()).unwrap();
        std::fs::write(types.join("broken.star"), "def (").unwrap();
    })
    .await;
    // The installed file gets an error: its earlier definition is kept,
    // with the error beside it.
    std::fs::write(fixture.types().join("flask.star"), "secret = 1\ndef (").unwrap();
    reload(&fixture).await;

    let (_, for_admin) = send(
        &fixture,
        "GET",
        "/api/v1/content-types",
        Some(&fixture.admin),
        None,
    )
    .await;
    let flask = |list: &serde_json::Value| {
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "flask")
            .cloned()
            .unwrap()
    };
    assert_eq!(flask(&for_admin)["file"], "flask.star");
    assert!(flask(&for_admin)["load_error"].is_string(), "{for_admin}");
    assert_eq!(for_admin["skipped"][0]["file"], "broken.star");

    let plain = plain_token(&fixture).await;
    let (status, for_others) =
        send(&fixture, "GET", "/api/v1/content-types", Some(&plain), None).await;
    assert_eq!(status, StatusCode::OK);
    // The type is listed, as a type of the operator's, and nothing of
    // the server's files.
    assert_eq!(flask(&for_others)["origin"], "operator");
    assert!(flask(&for_others).get("file").is_none(), "{for_others}");
    assert!(
        flask(&for_others).get("load_error").is_none(),
        "{for_others}"
    );
    assert!(for_others.get("skipped").is_none(), "{for_others}");
    let text = for_others.to_string();
    assert!(!text.contains(".star"), "{text}");
    assert_eq!(names(&for_others), names(&for_admin));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caller_who_may_not_check_or_detect_is_refused_before_the_body_is_read() {
    let fixture = fixture(|_| {}).await;
    let plain = plain_token(&fixture).await;
    // A body larger than either route takes. Were it read first, the
    // answer would be about the body.
    let huge = Body::from(vec![b'x'; 8 * 1024 * 1024]);
    let ask = |path: &'static str, token: Option<String>, body: Body| {
        let router = fixture.router.clone();
        async move {
            let mut request = Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json");
            if let Some(token) = token {
                request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
            }
            let mut request = request.body(body).unwrap();
            request.extensions_mut().insert(Ctx {
                request_id: "test-request".to_owned(),
                client: [127, 0, 0, 1].into(),
                https: false,
            });
            router.oneshot(request).await.unwrap().status()
        }
    };
    assert_eq!(
        ask("/api/v1/content-types/check", None, huge).await,
        StatusCode::UNAUTHORIZED
    );
    let huge = || Body::from(vec![b'x'; 8 * 1024 * 1024]);
    assert_eq!(
        ask("/api/v1/content-types/check", Some(plain), huge()).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        ask("/api/v1/content-types/detect", None, huge()).await,
        StatusCode::UNAUTHORIZED
    );
    // An administrator's body of that size is refused for its size.
    assert_eq!(
        ask(
            "/api/v1/content-types/check",
            Some(fixture.admin.clone()),
            huge()
        )
        .await,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_file_name_of_a_check_is_a_plain_name() {
    let fixture = fixture(|_| {}).await;
    for name in [
        "../../etc/passwd",
        "a b.star",
        "x\u{1b}[31m.star",
        "-rf.star",
    ] {
        let (status, body) = send(
            &fixture,
            "POST",
            "/api/v1/content-types/check",
            Some(&fixture.admin),
            Some(serde_json::json!({"source": flask_star(), "file": name})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {body}");
        assert_eq!(body["code"], "request.invalid");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn of_two_reloads_at_once_the_later_file_is_the_one_in_use() {
    let fixture = fixture(|_| {}).await;
    let version = |fixture: &Fixture| {
        fixture
            .app
            .registry
            .get("flask")
            .map(|t| t.definition_version)
    };
    for round in 0..5 {
        let first = format!("1.{round}.0");
        let second = format!("1.{round}.1");
        std::fs::write(
            fixture.types().join("flask.star"),
            flask_star().replace("1.0.0", &first),
        )
        .unwrap();
        // The first reload is on its way, with the first text read or
        // about to be, when the file changes and a second one starts.
        let earlier = openseat_hub::content_dir::load(&fixture.app);
        let later = async {
            tokio::task::yield_now().await;
            std::fs::write(
                fixture.types().join("flask.star"),
                flask_star().replace("1.0.0", &second),
            )
            .unwrap();
            openseat_hub::content_dir::load(&fixture.app).await
        };
        let (earlier, later) = tokio::join!(earlier, later);
        earlier.unwrap();
        later.unwrap();
        assert_eq!(version(&fixture).as_deref(), Some(second.as_str()));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_hub_s_check_lists_the_operator_s_types_and_judges_owners_by_the_hub_s_user() {
    use openseat_hub::check::check_content_types;
    let fixture = fixture(|types| {
        std::fs::write(types.join("flask.star"), flask_star()).unwrap();
        std::fs::write(types.join("broken.star"), "x = 1\ndef (").unwrap();
        std::fs::write(
            types.join("deep.star"),
            format!("x = {}1{}\n", "(".repeat(100_000), ")".repeat(100_000)),
        )
        .unwrap();
    })
    .await;
    let checker = &fixture.app.checker;
    let config = &fixture.app.config;
    let (mut text, mut problems) = (String::new(), 0);
    check_content_types(&mut text, config, checker, &mut problems).await;
    assert!(text.contains("  flask.star: type `flask`"), "{text}");
    assert!(text.contains("PROBLEM: broken.star: line 2: "), "{text}");
    assert!(text.contains("PROBLEM: deep.star: line 1: "), "{text}");
    assert!(text.contains("levels deep"), "{text}");
    assert_eq!(problems, 2);

    // A directory any user can write is a problem as a whole.
    std::fs::set_permissions(fixture.types(), std::fs::Permissions::from_mode(0o777)).unwrap();
    let (mut text, mut problems) = (String::new(), 0);
    check_content_types(&mut text, config, checker, &mut problems).await;
    assert!(text.contains("PROBLEM: "), "{text}");
    assert!(!text.contains("flask.star"), "{text}");
    assert_eq!(problems, 1);

    // No directory: no operator types, and no problem.
    let mut absent = config.clone();
    absent.content_types.dir = fixture.types().join("absent");
    std::fs::set_permissions(fixture.types(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let (mut text, mut problems) = (String::new(), 0);
    check_content_types(&mut text, &absent, checker, &mut problems).await;
    assert!(text.contains("  none"), "{text}");
    assert_eq!(problems, 0);
}

/// The descriptors this test program was itself given without
/// close-on-exec, with what each one is: whatever started it (a CI
/// runner run without `sudo`, a shell) may leave some open. No code of
/// the Hub makes one: Rust opens every descriptor close-on-exec. They
/// pass through any process to its children unless that process marks
/// them, which Rust cannot do without `unsafe`, so the Hub does not;
/// see docs/security-review.md.
fn inherited_without_close_on_exec() -> std::collections::BTreeMap<u32, String> {
    const O_CLOEXEC: u32 = 0o2_000_000;
    let mut inherited = std::collections::BTreeMap::new();
    for entry in std::fs::read_dir("/proc/self/fd").unwrap() {
        let name = entry.unwrap().file_name();
        let Some(number) = name.to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        // Gone already: the directory being listed, or one another test closed.
        let Ok(info) = std::fs::read_to_string(format!("/proc/self/fdinfo/{number}")) else {
            continue;
        };
        let Ok(target) = std::fs::read_link(format!("/proc/self/fd/{number}")) else {
            continue;
        };
        let flags = info
            .lines()
            .find_map(|line| line.strip_prefix("flags:"))
            .and_then(|flags| u32::from_str_radix(flags.trim(), 8).ok())
            .unwrap();
        if number > 2 && flags & O_CLOEXEC == 0 {
            inherited.insert(number, target.display().to_string());
        }
    }
    inherited
}

#[tokio::test(flavor = "multi_thread")]
async fn a_child_of_a_running_hub_inherits_nothing_but_its_three_pipes() {
    let inherited = inherited_without_close_on_exec();
    if !inherited.is_empty() {
        println!(
            "NOTE: this test program was given descriptors without close-on-exec; \
             they are not counted as the Hub's: {inherited:?}"
        );
    }
    let fixture = fixture(|_| {}).await;
    // The Hub of this fixture has its database, its keys and its log
    // files open. A stand-in for the child writes down what it was
    // given.
    let seen = fixture.dir.path().join("descriptors");
    let script = fixture.dir.path().join("child.sh");
    // The shell becomes `ls`, which lists what it has open: what the
    // shell was given, its output in the place of one pipe, and the
    // directory it is listing.
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nexec /bin/ls -l /proc/self/fd > {}\n",
            seen.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let checker = Checker::new(&script);
    let _ = checker
        .vet("a.star", "x = 1", fixture.app.registry.limits())
        .await;
    let listed = std::fs::read_to_string(&seen).unwrap();
    let mut pipes = 0;
    for line in listed.lines().filter(|line| line.contains(" -> ")) {
        let (before, target) = line.rsplit_once(" -> ").unwrap();
        let number: u32 = before.rsplit(' ').next().unwrap().parse().unwrap();
        if number <= 2 && target.starts_with("pipe:") {
            pipes += 1;
            continue;
        }
        let its_own = target.ends_with("descriptors") || target.starts_with("/proc/");
        if inherited.get(&number).map(String::as_str) == Some(target) {
            continue;
        }
        assert!(
            its_own,
            "the child was given descriptor {number}: {target}\n{listed}"
        );
    }
    assert_eq!(pipes, 2, "{listed}");
}

/// Measured, not gating: the specification's target is a reload of 50
/// definitions within a second. Each new text is first tried in a
/// process, one for all the new files of a reload; an unchanged file
/// starts none.
#[tokio::test(flavor = "multi_thread")]
async fn fifty_new_definitions_are_loaded_through_one_child_and_the_time_is_printed() {
    let fixture = fixture(|_| {}).await;
    for n in 0..50 {
        std::fs::write(
            fixture.types().join(format!("type-{n:02}.star")),
            flask_star().replace("name = \"flask\"", &format!("name = \"type-{n:02}\"")),
        )
        .unwrap();
    }
    let started = std::time::Instant::now();
    let (_, answer) = reload(&fixture).await;
    let first = started.elapsed();
    let items = answer["items"].as_array().unwrap();
    assert_eq!(items.len(), 50);
    assert!(
        items.iter().all(|item| item["result"] == "loaded"),
        "{answer}"
    );
    let started = std::time::Instant::now();
    let (_, answer) = reload(&fixture).await;
    let again = started.elapsed();
    assert!(
        answer["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["result"] == "unchanged"),
        "{answer}"
    );
    eprintln!(
        "MEASURED: a reload of 50 new definitions took {} ms; a reload of the same 50, \
         unchanged, took {} ms",
        first.as_millis(),
        again.as_millis()
    );
    // No child is started for a text that is in use.
    assert!(again < first, "{again:?} and {first:?}");
}

/// A definition that loads, and whose `detect` and `plan` build a value
/// inside itself so many times that the process holding it ends.
fn deep_star(name: &str) -> String {
    format!(
        "content_type(name = \"{name}\", api_version = 1, definition_version = \"1\", \
         kind = \"service\", slot_unit = \"request\")\n\
         def _nest():\n    x = []\n    for i in range(200000):\n        x = [x]\n    return x\n\
         def detect(bundle):\n    return match(reason = str(_nest())[:5])\n\
         def plan(ctx):\n    fail(\"plan.lockfile_missing\", str(_nest())[:5])\n"
    )
}

fn flask_project() -> DetectRequest {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/flask");
    let lock = std::fs::read_to_string(fixture.join("uv.lock")).unwrap();
    DetectRequest {
        files: vec![DetectFile {
            path: "uv.lock".to_owned(),
            size: lock.len() as u64,
            mode: 0o644,
        }],
        contents: [("uv.lock".to_owned(), lock)].into(),
    }
}

async fn plan_of(
    fixture: &Fixture,
    content_type: &str,
) -> Result<openseat_types::plan::VersionPlan, openseat_types::Error> {
    let registry = Arc::clone(&fixture.app.registry);
    let content_type = content_type.to_owned();
    tokio::task::spawn_blocking(move || {
        registry.plan(
            &content_type,
            &flask_project().into_facts(),
            &Default::default(),
            &SpaceInfo {
                name: "api".into(),
                base_path: String::new(),
                ..Default::default()
            },
            &Platform::default(),
        )
    })
    .await
    .unwrap()
}

/// `detect` and `plan` of an operator's type run in a child at every
/// call. A definition that would end the process that evaluates it ends
/// that child: the caller gets an error with the limit's code, the other
/// types answer, and this process, which stands for the Hub, goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_type_whose_detect_or_plan_would_end_the_hub_ends_a_child_and_the_other_types_answer() {
    let fixture = fixture(|types| {
        std::fs::write(types.join("flask.star"), flask_star()).unwrap();
        std::fs::write(types.join("deep.star"), deep_star("deep")).unwrap();
        std::fs::write(types.join("deeper.star"), deep_star("deeper")).unwrap();
    })
    .await;
    let (_, list) = send(
        &fixture,
        "GET",
        "/api/v1/content-types",
        Some(&fixture.admin),
        None,
    )
    .await;
    let loaded = names(&list);
    for name in ["flask", "deep", "deeper"] {
        assert!(loaded.contains(&name.to_owned()), "{list}");
    }

    // --- detect: one child for the three, then one each ---
    let registry = Arc::clone(&fixture.app.registry);
    let report =
        tokio::task::spawn_blocking(move || registry.detect_report(&flask_project().into_facts()))
            .await
            .unwrap();
    let matched: Vec<&str> = report
        .matches
        .iter()
        .map(|m| m.content_type.as_str())
        .collect();
    assert!(matched.contains(&"flask"), "{report:?}");
    let skipped: Vec<&str> = report
        .skipped
        .iter()
        .map(|s| s.content_type.as_str())
        .collect();
    assert_eq!(skipped, ["deep", "deeper"], "{report:?}");
    for skipped in &report.skipped {
        assert_eq!(
            skipped.error.code,
            ErrorCode::PlanScriptLimit,
            "{skipped:?}"
        );
        // On a slow machine the evaluation's time can end before its stack
        // does: either limit ends the child, and the Hub answers.
        assert!(
            (skipped.error.message.contains("used up its stack")
                || skipped.error.message.contains("ran longer than"))
                && skipped.error.message.contains(&skipped.content_type),
            "{skipped:?}"
        );
    }
    // The API's answer names the type that fits.
    let (status, answer) = send(
        &fixture,
        "POST",
        "/api/v1/content-types/detect",
        Some(&fixture.admin),
        Some(serde_json::to_value(flask_project()).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert!(
        answer["matches"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["type"] == "flask"),
        "{answer}"
    );

    // --- plan ---
    let refused = plan_of(&fixture, "deep").await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::PlanScriptLimit, "{refused:?}");
    assert!(refused.message.contains("used up its stack"), "{refused:?}");
    assert!(
        refused.message.contains("`deep` (`deep.star`)"),
        "{refused:?}"
    );
    // The plan a child made is the plan this process would have made.
    let outside = plan_of(&fixture, "flask").await.unwrap();
    let here = Registry::load(
        &[DefinitionSource::new("flask.star", flask_star()).unverified()],
        fixture.app.registry.limits().clone(),
    )
    .unwrap()
    .plan(
        "flask",
        &flask_project().into_facts(),
        &Default::default(),
        &SpaceInfo {
            name: "api".into(),
            base_path: String::new(),
            ..Default::default()
        },
        &Platform::default(),
    )
    .unwrap();
    assert_eq!(outside, here);
    // What the child costs a deployment: the time of one plan.
    let started = std::time::Instant::now();
    for _ in 0..10 {
        plan_of(&fixture, "flask").await.unwrap();
    }
    let in_a_child = started.elapsed() / 10;
    let started = std::time::Instant::now();
    for _ in 0..10 {
        let _ = plan_of(&fixture, "fastapi").await;
    }
    let in_the_hub = started.elapsed() / 10;
    eprintln!(
        "MEASURED: `plan` of an operator's type, in a child, took {} ms; `plan` of a built-in \
         type, in the Hub's process, took {} us",
        in_a_child.as_millis(),
        in_the_hub.as_micros()
    );
    // What a definition says with `fail` comes through with its code.
    let mut bare = flask_project();
    bare.contents.clear();
    bare.files.clear();
    let registry = Arc::clone(&fixture.app.registry);
    let told = tokio::task::spawn_blocking(move || {
        registry.plan(
            "flask",
            &bare.into_facts(),
            &Default::default(),
            &SpaceInfo {
                name: "api".into(),
                base_path: String::new(),
                ..Default::default()
            },
            &Platform::default(),
        )
    })
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(told.code, ErrorCode::PlanLockfileMissing, "{told:?}");
    assert!(told.message.contains("flask needs uv.lock"), "{told:?}");
}

/// One new file that ends the child that loads the files of a reload is
/// found by loading each in a child of its own: it alone is refused.
#[tokio::test(flavor = "multi_thread")]
async fn of_the_new_files_of_a_reload_the_one_that_ends_the_child_is_the_only_one_refused() {
    // The child ends for its stack, and a busy machine may take longer to
    // come so far, or to load a good file, than a Hub allows by default.
    let fixture = fixture_within("120s", |_| {}).await;
    for n in 0..4 {
        std::fs::write(
            fixture.types().join(format!("type-{n}.star")),
            flask_star().replace("name = \"flask\"", &format!("name = \"type-{n}\"")),
        )
        .unwrap();
    }
    std::fs::write(
        fixture.types().join("type-2a.star"),
        format!("{}\n_x = _nest()\n", deep_star("inside")),
    )
    .unwrap();
    let (_, answer) = reload(&fixture).await;
    let items = answer["items"].as_array().unwrap();
    assert_eq!(items.len(), 5, "{answer}");
    for item in items {
        if item["file"] == "type-2a.star" {
            assert_ne!(item["result"], "loaded", "{answer}");
            assert!(item.to_string().contains("used up its stack"), "{answer}");
        } else {
            assert_eq!(item["result"], "loaded", "{answer}");
        }
    }
}

/// L1 (review of 6.1-H): a child that the Hub may not stop ends itself
/// after the deadline it was given. In the Hub's pod, under the container
/// runtime's default AppArmor profile, one process of the container may
/// not signal another, so the parent's stop at the hard time limit is
/// refused; and a definition inside one long operation, which the engine
/// does not look into (here with its time limit far away, and no processor
/// limit), runs on until it is done. The real child is started and never
/// stopped here.
#[test]
fn a_child_that_is_not_stopped_ends_itself_at_its_deadline() {
    use std::io::Write;
    let request = serde_json::json!({
        "file_name": "spin.star",
        // One long operation, between two of the engine's looks at the
        // clock: the decimal form of a number of some 50 million bits
        // (half a minute and more, unoptimized).
        "source": "def spin():\n    x = 3\n    for i in range(24):\n        x = x * x\n    return str(x)\n\nspin()\n",
        "load_only": true,
        "project": null,
        "builtin": [],
        "space_kinds": {},
        "platform": Platform::default(),
        "eval_timeout_ms": 600_000,
        "eval_memory": 64u64 << 20,
        "max_file": 1u64 << 20,
        "cpu_seconds": 0,
        "set_limits": false,
        "deadline_ms": 1_500,
    });
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_openseat-hub"))
        .arg(openseat_hub::eval_child::COMMAND)
        .env_clear()
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(request.to_string().as_bytes()).unwrap();
    drop(stdin);
    let began = std::time::Instant::now();
    let ended = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if began.elapsed() > std::time::Duration::from_secs(20) {
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    let Some(status) = ended else {
        let _ = child.kill();
        let _ = child.wait();
        panic!("the child ran on for 20 s past its deadline of 1.5 s");
    };
    assert!(!status.success(), "{status:?}");
    // It exits, by a code: a signal to itself, as `abort` sends, is
    // refused under the container runtime's AppArmor profile, and the
    // process then dies of a fault (and dumps its core).
    assert_eq!(
        status.code(),
        Some(openseat_hub::eval_child::DEADLINE_EXIT_CODE),
        "{status:?}"
    );
    let mut said = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut said).unwrap();
    assert!(said.contains("hard time limit passed"), "{said}");
    assert!(began.elapsed() >= std::time::Duration::from_millis(1_400));
}
