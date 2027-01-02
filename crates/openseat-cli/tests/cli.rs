//! The built `openseat` run against a server that speaks the API's types.

mod common;

use common::{Home, Mock, Recorded, Reply, TOKEN, archive_names, error, json, run};
use openseat_types::api::admin::UploadedProgram;
use openseat_types::api::auth::{
    PasswordChangeRequired, PasswordRequest, TokenRequest, TokenResponse,
};
use openseat_types::api::bundles::Bundle;
use openseat_types::api::caches::CacheCleared;
use openseat_types::api::changes::{Change, ChangeKind, ChangeState};
use openseat_types::api::content_types::{DetectMatch, DetectRequest, DetectResponse};
use openseat_types::api::deployments::{
    CreateDeployment, Deployment, DeploymentLogEvent, DeploymentState, LineEvent, PhaseEvent,
    PhaseStatus, ResultEvent,
};
use openseat_types::api::galaxies::{CreateGalaxy, Galaxy, GalaxyMember, PutMember, UpdateGalaxy};
use openseat_types::api::roles::CreateRole;
use openseat_types::api::secrets::{PutSecret, SecretBatch, SecretList, SecretSummary};
use openseat_types::api::spaces::{
    CreateSpace, Space, SpaceKind, SpaceState, SpaceSummary, UpdateSpace,
};
use openseat_types::api::users::User;
use openseat_types::api::versions::{Program, Version};
use openseat_types::api::{ErrorBody, LogStream, Page, Phase, SseFrame, Timestamp};
use openseat_types::error::{Error, ErrorCode};
use openseat_types::id::{BundleId, ChangeId, DeploymentId, RunId, SpaceId, UserId, VersionId};
use openseat_types::project::{ProjectFile, Visibility};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const PASSWORD: &str = "correct horse battery";
const SECRET_VALUE: &str = "s3cr3t-value-never-shown";
const URL: &str = "https://demo.apps.example.com/";

fn ts() -> Timestamp {
    "2026-11-29T12:00:00Z".parse().unwrap()
}

fn user() -> User {
    User {
        id: UserId::new(),
        name: "alice".into(),
        email: Some("alice@example.com".into()),
        role: "publisher".into(),
        roles: Vec::new(),
        disabled: false,
        mail_off: false,
        must_change_password: false,
        groups: vec!["analysts".into()],
        revision: 3,
        created_at: ts(),
        updated_at: ts(),
        one_time_password: None,
        permissions: Vec::new(),
        ownerless: None,
        number: Some(1),
    }
}

fn space(revision: i64, active_version: Option<u32>) -> Space {
    Space {
        id: SpaceId::new(),
        name: "demo".parse().unwrap(),
        content_type: "fastapi".into(),
        kind: Some(SpaceKind::Service),
        external: None,
        title: None,
        owner: "alice".into(),
        owner_kind: Default::default(),
        galaxy: None,
        visibility: Visibility::Private,
        url: URL.into(),
        state: SpaceState::Serving,
        next_probe_at: None,
        active_version,
        current_output: None,
        last_run: None,
        settings: Default::default(),
        self_access: false,
        owner_approval: None,
        revision,
        created_at: ts(),
        updated_at: ts(),
        type_missing: false,
        backend: None,
        unprotected: Vec::new(),
        state_detail: None,
        container_uid: None,
        note: None,
        mounts: None,
        my_galaxy_permissions: Vec::new(),
        my_permissions: Vec::new(),
        nodes: Vec::new(),
    }
}

fn change(id: ChangeId, kind: ChangeKind, state: ChangeState) -> Change {
    Change {
        id,
        space: "demo".parse().unwrap(),
        kind,
        state,
        error: None,
        note: None,
        created_at: ts(),
        finished_at: None,
    }
}

/// A project directory with a valid project file and one source file.
fn fastapi_project(home: &Home) -> std::path::PathBuf {
    let dir = home.project("demo");
    fs::write(
        dir.join("openseat.toml"),
        "schema_version = 1\n\n[space]\nname = \"demo\"\ntype = \"fastapi\"\n",
    )
    .unwrap();
    fs::write(dir.join("main.py"), "app = None\n").unwrap();
    fs::write(dir.join("uv.lock"), "version = 1\n").unwrap();
    dir
}

// ---- sign-in ----

#[test]
fn login_stores_a_token_only_its_owner_can_read() {
    let mock = Mock::start(|r| {
        if r.is("POST", "/api/v1/auth/token") {
            let request: TokenRequest = r.json();
            assert_eq!(request.username, "alice");
            assert_eq!(request.password, PASSWORD);
            assert!(!request.label.is_empty());
            assert!(!request.admin);
            assert_eq!(r.header("authorization"), None);
            return json(
                200,
                &TokenResponse {
                    id: None,
                    token: TOKEN.into(),
                    expires_at: ts(),
                },
            );
        }
        None
    });
    let home = Home::new();
    let ran = run(
        home.command().args([
            "login",
            "--server",
            &mock.url,
            "-u",
            "alice",
            "--password-stdin",
        ]),
        &format!("{PASSWORD}\n"),
    )
    .expect(0);
    assert!(ran.stdout.contains("Signed in to"), "{ran:#?}");
    // Neither the token nor the password is ever printed.
    assert!(
        !ran.all().contains(TOKEN) && !ran.all().contains(PASSWORD),
        "{ran:#?}"
    );

    let path = home.config_path();
    assert!(fs::read_to_string(&path).unwrap().contains(TOKEN));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // The stored profile is enough for the next command.
    let mock2_requests = {
        let ran = run(home.command().args(["whoami", "--json"]), "");
        // `/users/me` is not served by this mock: the token was sent and
        // the answer is its 404.
        assert_eq!(ran.code, 1, "{ran:#?}");
        mock.calls("GET", "/api/v1/users/me")
    };
    assert_eq!(
        mock2_requests[0].header("authorization"),
        Some(format!("Bearer {TOKEN}").as_str())
    );
}

#[test]
fn login_replaces_a_one_time_password_with_the_change_token() {
    const NEW: &str = "a new long password";
    let mock = Mock::start(|r| {
        if r.is("POST", "/api/v1/auth/token") {
            let request: TokenRequest = r.json();
            if request.password == NEW {
                return json(
                    200,
                    &TokenResponse {
                        id: None,
                        token: TOKEN.into(),
                        expires_at: ts(),
                    },
                );
            }
            let body = ErrorBody::from(
                Error::new(
                    ErrorCode::AuthPasswordChangeRequired,
                    "The one-time password must be replaced.",
                )
                .with_detail(PasswordChangeRequired {
                    change_token: "osc_change".into(),
                }),
            );
            return json(403, &body);
        }
        if r.is("POST", "/api/v1/auth/password") {
            assert_eq!(r.header("authorization"), Some("Bearer osc_change"));
            let request: PasswordRequest = r.json();
            assert_eq!(request.new_password, NEW);
            assert_eq!(request.current_password, None);
            return Some(Reply::Empty(204));
        }
        None
    });
    let home = Home::new();
    let ran = run(
        home.command().args([
            "login",
            "--server",
            &mock.url,
            "-u",
            "alice",
            "--password-stdin",
        ]),
        &format!("{PASSWORD}\n{NEW}\n"),
    )
    .expect(0);
    assert!(
        !ran.all().contains("osc_change") && !ran.all().contains(NEW),
        "{ran:#?}"
    );
    assert_eq!(mock.calls("POST", "/api/v1/auth/token").len(), 2);
    assert!(
        fs::read_to_string(home.config_path())
            .unwrap()
            .contains(TOKEN)
    );

    // A new password that is too short is refused before it is sent.
    let home = Home::new();
    let ran = run(
        home.command().args([
            "login",
            "--server",
            &mock.url,
            "-u",
            "alice",
            "--password-stdin",
        ]),
        &format!("{PASSWORD}\nshort\n"),
    )
    .expect(2);
    assert!(ran.stderr.contains("at least 12"), "{ran:#?}");
    assert!(!home.config_path().exists());
}

#[test]
fn a_wrong_password_exits_3_with_the_code_and_stores_nothing() {
    let mock = Mock::start(|r| {
        r.is("POST", "/api/v1/auth/token")
            .then(|| {
                error(
                    ErrorCode::AuthInvalidCredentials,
                    "The user name or password is wrong.",
                )
            })
            .flatten()
    });
    let home = Home::new();
    let ran = run(
        home.command().args([
            "login",
            "--server",
            &mock.url,
            "-u",
            "alice",
            "--password-stdin",
        ]),
        "wrong password\n",
    )
    .expect(3);
    assert!(ran.stderr.contains("auth.invalid_credentials"), "{ran:#?}");
    assert!(!home.config_path().exists());
}

#[test]
fn whoami_prints_the_user_as_the_api_type() {
    let me = user();
    let expected = me.clone();
    let mock = Mock::start(move |r| {
        if r.is("GET", "/api/v1/users/me") {
            assert_eq!(
                r.header("authorization"),
                Some(format!("Bearer {TOKEN}").as_str())
            );
            return json(200, &me);
        }
        None
    });
    let home = Home::new();
    let ran = run(home.signed_in(&mock).args(["whoami", "--json"]), "").expect(0);
    assert_eq!(ran.parse::<User>(), expected);
    let ran = run(home.signed_in(&mock).arg("whoami"), "").expect(0);
    assert!(
        ran.stdout.contains("alice") && ran.stdout.contains("publisher"),
        "{ran:#?}"
    );
    assert!(!ran.all().contains(TOKEN));
}

#[test]
fn without_a_token_a_command_exits_3_and_says_how_to_sign_in() {
    let mock = Mock::start(|_| None);
    let home = Home::new();
    let ran = run(home.command().args(["whoami", "--server", &mock.url]), "").expect(3);
    assert!(ran.stderr.contains("openseat login"), "{ran:#?}");
    // Nothing but `/meta` was asked.
    assert!(mock.requests().iter().all(|r| r.path == "/api/v1/meta"));
}

#[cfg(unix)]
#[test]
fn a_credentials_file_others_can_read_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let mock = Mock::start(|_| None);
    let home = Home::new();
    let path = home.config_path();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        format!(
            "current = \"default\"\n[profiles.default]\nserver = \"{}\"\ntoken = \"{TOKEN}\"\n",
            mock.url
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let ran = run(home.command().arg("whoami"), "").expect(2);
    assert!(ran.stderr.contains("chmod 600"), "{ran:#?}");
    assert!(mock.requests().is_empty());

    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    run(home.command().arg("whoami"), "");
    assert_eq!(mock.calls("GET", "/api/v1/users/me").len(), 1);
}

#[test]
fn a_stored_token_is_not_sent_to_another_server() {
    let trusted = Mock::start(|_| None);
    let other = Mock::start(|_| None);
    let home = Home::new();
    let path = home.config_path();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        format!(
            "[profiles.default]\nserver = \"{}\"\ntoken = \"{TOKEN}\"\n",
            trusted.url
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    run(home.command().args(["whoami", "--server", &other.url]), "").expect(3);
    assert!(
        other
            .requests()
            .iter()
            .all(|r| r.header("authorization").is_none()),
        "the token of one server reached another"
    );
}

// ---- the server as a whole ----

#[test]
fn a_server_of_another_api_version_is_refused_with_an_explanation() {
    let mut meta = common::meta();
    meta.api_versions = vec!["v2".into(), "v3".into()];
    meta.server_version = "9.0.0".into();
    let mock = Mock::start_with_meta(meta, |_| None);
    let home = Home::new();
    let ran = run(home.signed_in(&mock).arg("whoami"), "").expect(4);
    for part in ["v2, v3", "speaks v1", "9.0.0", "too old"] {
        assert!(ran.stderr.contains(part), "{part}: {ran:#?}");
    }
    assert_eq!(mock.requests().len(), 1, "only /meta was asked");
}

#[test]
fn a_server_that_cannot_be_reached_exits_4() {
    // A port nothing listens on: bound, read, and closed again.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let home = Home::new();
    let ran = run(
        home.command()
            .env("OPENSEAT_SERVER", format!("http://127.0.0.1:{port}"))
            .env("OPENSEAT_TOKEN", TOKEN)
            .arg("whoami"),
        "",
    )
    .expect(4);
    assert!(ran.stderr.contains("cannot reach the server"), "{ran:#?}");
    assert!(!ran.all().contains(TOKEN));
}

#[test]
fn a_redirect_is_not_followed_and_the_token_stays() {
    let elsewhere = Mock::start(|_| None);
    let target = format!("{}/api/v1/users/me", elsewhere.url);
    let mock = Mock::start(move |r| {
        r.is("GET", "/api/v1/users/me")
            .then(|| Reply::Redirect(target.clone()))
    });
    let home = Home::new();
    let ran = run(home.signed_in(&mock).arg("whoami"), "").expect(4);
    assert!(ran.stderr.contains("redirects"), "{ran:#?}");
    assert!(elsewhere.requests().is_empty());
}

#[test]
fn an_error_of_the_server_is_shown_with_its_code_and_request_id() {
    let mock = Mock::start(|r| {
        r.is("GET", "/api/v1/spaces/demo/versions")
            .then(|| {
                error(
                    ErrorCode::AuthForbidden,
                    "You need the collaborator role on demo.",
                )
            })
            .flatten()
    });
    let home = Home::new();
    let ran = run(home.signed_in(&mock).args(["versions", "-s", "demo"]), "").expect(3);
    for part in [
        "auth.forbidden",
        "collaborator role",
        "fault: caller",
        "request id: req-0193",
    ] {
        assert!(ran.stderr.contains(part), "{part}: {ran:#?}");
    }
    // With --json the error is the API's error body.
    let ran = run(
        home.signed_in(&mock)
            .args(["versions", "-s", "demo", "--json"]),
        "",
    )
    .expect(3);
    let value: serde_json::Value = serde_json::from_str(&ran.stderr).unwrap();
    let body: ErrorBody = serde_json::from_value(value["error"].clone()).unwrap();
    assert_eq!(body.code, ErrorCode::AuthForbidden);
}

#[test]
fn an_answer_that_is_not_from_a_hub_exits_4_and_a_new_code_is_still_shown() {
    let mock = Mock::start(|r| {
        if r.is("GET", "/api/v1/users/me") {
            return Some(Reply::Text(502, "<html>Bad Gateway</html>".into()));
        }
        if r.is("GET", "/api/v1/content-types") {
            return Some(Reply::Json(
                400,
                serde_json::json!({"code": "future.code", "message": "Something new.", "fault": "caller"}),
            ));
        }
        None
    });
    let home = Home::new();
    let ran = run(home.signed_in(&mock).arg("whoami"), "").expect(4);
    assert!(ran.stderr.contains("502"), "{ran:#?}");
    let ran = run(home.signed_in(&mock).args(["content-types", "list"]), "").expect(1);
    assert!(
        ran.stderr.contains("future.code: Something new."),
        "{ran:#?}"
    );
}

// ---- init ----

#[test]
fn init_asks_the_server_and_writes_the_best_match() {
    let mock = Mock::start(|r| {
        if r.is("POST", "/api/v1/content-types/detect") {
            let request: DetectRequest = r.json();
            assert!(request.within_limits());
            let paths: Vec<&str> = request.files.iter().map(|f| f.path.as_str()).collect();
            assert_eq!(
                paths,
                ["app.R", "data/big.csv", "renv.lock"],
                "ignored files are not listed"
            );
            assert_eq!(
                request
                    .contents
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                ["app.R", "renv.lock"],
                "only small candidate files are sent"
            );
            return json(
                200,
                &DetectResponse {
                    matches: vec![
                        DetectMatch {
                            content_type: "shiny-r".into(),
                            reason: "renv.lock with app.R".into(),
                            priority: 1,
                        },
                        DetectMatch {
                            content_type: "plumber".into(),
                            reason: "renv.lock lists plumber".into(),
                            priority: 0,
                        },
                    ],
                },
            );
        }
        None
    });
    let home = Home::new();
    let dir = home.project("Sales Dashboard");
    fs::write(dir.join("app.R"), "library(shiny)\n").unwrap();
    fs::write(
        dir.join("renv.lock"),
        r#"{"R": {"Version": "4.4.1"}, "Packages": {}}"#,
    )
    .unwrap();
    fs::write(dir.join(".env"), "KEY=1\n").unwrap();
    fs::create_dir_all(dir.join("data")).unwrap();
    fs::write(dir.join("data/big.csv"), "a,b\n").unwrap();
    fs::create_dir_all(dir.join("renv/library")).unwrap();
    fs::write(dir.join("renv/library/x"), "x").unwrap();

    let ran = run(home.signed_in(&mock).arg("init").current_dir(&dir), "").expect(0);
    assert!(
        ran.stdout.contains("shiny-r: renv.lock with app.R"),
        "{ran:#?}"
    );
    assert!(
        ran.stdout.contains("plumber: renv.lock lists plumber"),
        "{ran:#?}"
    );
    let file = ProjectFile::parse(&fs::read_to_string(dir.join("openseat.toml")).unwrap()).unwrap();
    assert_eq!(file.space.name.as_str(), "sales-dashboard");
    assert_eq!(file.space.content_type, "shiny-r");
    // The interpreter version comes from renv.lock.
    assert_eq!(file.runtime.get("r").map(String::as_str), Some("4.4"));

    // An existing file is kept unless --force is given.
    let before = fs::read_to_string(dir.join("openseat.toml")).unwrap();
    let ran = run(
        home.signed_in(&mock)
            .args(["init", "--type", "plumber"])
            .current_dir(&dir),
        "",
    )
    .expect(2);
    assert!(ran.stderr.contains("--force"), "{ran:#?}");
    assert_eq!(
        fs::read_to_string(dir.join("openseat.toml")).unwrap(),
        before
    );
    run(
        home.signed_in(&mock)
            .args(["init", "--type", "plumber", "--force"])
            .current_dir(&dir),
        "",
    )
    .expect(0);
    assert!(
        fs::read_to_string(dir.join("openseat.toml"))
            .unwrap()
            .contains("plumber")
    );
}

#[test]
fn init_asks_the_publisher_when_two_types_fit_equally() {
    let mock = Mock::start(|r| {
        r.is("POST", "/api/v1/content-types/detect").then(|| {
            let matches = ["fastapi", "streamlit"]
                .iter()
                .map(|name| DetectMatch {
                    content_type: (*name).into(),
                    reason: format!("the lockfile lists {name}"),
                    priority: 2,
                })
                .collect();
            Reply::Json(
                200,
                serde_json::to_value(DetectResponse { matches }).unwrap(),
            )
        })
    });
    let home = Home::new();
    let dir = home.project("app");
    fs::write(dir.join("uv.lock"), "version = 1\n").unwrap();
    let ran = run(home.signed_in(&mock).arg("init").current_dir(&dir), "2\n").expect(0);
    assert!(ran.stderr.contains("fit equally well"), "{ran:#?}");
    assert!(
        fs::read_to_string(dir.join("openseat.toml"))
            .unwrap()
            .contains("streamlit")
    );

    // No answer: nothing is guessed and nothing is written.
    fs::remove_file(dir.join("openseat.toml")).unwrap();
    let ran = run(home.signed_in(&mock).arg("init").current_dir(&dir), "").expect(2);
    assert!(ran.stderr.contains("--type"), "{ran:#?}");
    assert!(!dir.join("openseat.toml").exists());
}

#[test]
fn init_with_a_type_needs_no_server() {
    let home = Home::new();
    let dir = home.project("reports");
    let ran = run(
        home.command()
            .args([
                "init",
                "--type",
                "shiny-python",
                "--name",
                "my-reports",
                "--title",
                "Reports",
                "--json",
            ])
            .current_dir(&dir),
        "",
    )
    .expect(0);
    let value: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();
    let printed: ProjectFile = serde_json::from_value(value["project"].clone()).unwrap();
    let file = ProjectFile::parse(&fs::read_to_string(dir.join("openseat.toml")).unwrap()).unwrap();
    assert_eq!(file, printed);
    assert_eq!(file.space.name.as_str(), "my-reports");
    assert_eq!(file.space.content_type, "shiny-python");
    assert_eq!(file.space.title.as_deref(), Some("Reports"));

    // Without a type and without a server there is nothing to go on.
    let other = home.project("other");
    let ran = run(home.command().arg("init").current_dir(&other), "").expect(2);
    assert!(ran.stderr.contains("--type"), "{ran:#?}");
    assert!(!other.join("openseat.toml").exists());
    // A name that cannot be a space name is refused.
    let ran = run(
        home.command()
            .args(["init", "--type", "fastapi", "--name", "Bad_Name"])
            .current_dir(&other),
        "",
    )
    .expect(2);
    assert!(ran.stderr.contains("not a valid space name"), "{ran:#?}");
}

#[test]
fn init_reads_a_connect_manifest() {
    let home = Home::new();
    let dir = home.project("api");
    fs::write(
        dir.join("manifest.json"),
        r#"{"version": 1, "metadata": {"appmode": "python-fastapi", "entrypoint": "service.main"},
            "python": {"version": "3.11.4", "package_manager": {"name": "pip"}}, "files": {}}"#,
    )
    .unwrap();
    // No server is configured: the manifest names the type.
    let ran = run(
        home.command()
            .args(["init", "--name", "orders"])
            .current_dir(&dir),
        "",
    )
    .expect(0);
    assert!(ran.stdout.contains("manifest.json"), "{ran:#?}");
    let file = ProjectFile::parse(&fs::read_to_string(dir.join("openseat.toml")).unwrap()).unwrap();
    assert_eq!(file.space.content_type, "fastapi");
    assert_eq!(file.runtime["entrypoint"], "service.main:app");
    assert_eq!(file.runtime["python"], "3.11");
}

/// A server that finds the types as the Hub's definitions do: `rust` where a
/// manifest it was sent names axum, and `script-rust` for any `Cargo.toml`.
fn cargo_detection() -> Mock {
    Mock::start(|r| {
        r.is("POST", "/api/v1/content-types/detect").then(|| {
            let request: DetectRequest = r.json();
            assert!(!request.contents.contains_key("Cargo.lock"));
            let a_match = |name: &str, reason: &str, priority| DetectMatch {
                content_type: name.into(),
                reason: reason.into(),
                priority,
            };
            let mut matches = Vec::new();
            if request.contents.values().any(|t| t.contains("\naxum = ")) {
                matches.push(a_match("rust", "Cargo.toml names axum", 0));
            }
            if request.files.iter().any(|f| f.path == "Cargo.toml") {
                matches.push(a_match("script-rust", "a Cargo.toml", -10));
            }
            Reply::Json(
                200,
                serde_json::to_value(DetectResponse { matches }).unwrap(),
            )
        })
    })
}

#[test]
fn init_writes_the_type_the_server_finds_for_a_cargo_project() {
    let mock = cargo_detection();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    for (fixture, content_type) in [("rust-axum", "rust"), ("script-rust", "script-rust")] {
        let home = Home::new();
        let dir = home.project(fixture);
        for name in ["Cargo.toml", "Cargo.lock"] {
            fs::copy(fixtures.join(fixture).join(name), dir.join(name)).unwrap();
        }
        fs::write(
            dir.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.97\"\n",
        )
        .unwrap();
        // Of a tool the project uses, not of what is deployed.
        fs::write(dir.join("requirements.txt"), "mkdocs\n").unwrap();
        let ran = run(home.signed_in(&mock).arg("init").current_dir(&dir), "").expect(0);
        assert!(
            ran.stdout.contains("Read rust-toolchain.toml: Rust 1.97"),
            "{ran:#?}"
        );
        assert_eq!(ran.stderr, "", "{fixture}");
        let text = fs::read_to_string(dir.join("openseat.toml")).unwrap();
        let file = ProjectFile::parse(&text).unwrap();
        assert_eq!(file.space.content_type, content_type);
        // The type reads the toolchain from the project itself.
        assert!(file.runtime.is_empty(), "{text}");
    }
}

/// The type is found by what `mix.lock` names, so its text is sent. Mix has a
/// lockfile of its own, and `mix.exs` is a program that nobody has to read.
#[test]
fn init_writes_the_type_the_server_finds_for_an_elixir_project() {
    let mock = Mock::start(|r| {
        r.is("POST", "/api/v1/content-types/detect").then(|| {
            let request: DetectRequest = r.json();
            assert!(!request.contents.contains_key("mix.exs"));
            assert!(request.files.iter().any(|f| f.path == "mix.exs"));
            let mut matches = Vec::new();
            if request
                .contents
                .get("mix.lock")
                .is_some_and(|text| text.contains("\"phoenix\":"))
            {
                matches.push(DetectMatch {
                    content_type: "elixir".into(),
                    reason: "mix.lock names phoenix".into(),
                    priority: 0,
                });
            }
            Reply::Json(
                200,
                serde_json::to_value(DetectResponse { matches }).unwrap(),
            )
        })
    });
    let home = Home::new();
    let dir = home.project("hello");
    fs::write(dir.join("mix.exs"), "defmodule Hello.MixProject do\nend\n").unwrap();
    let init = || run(home.signed_in(&mock).arg("init").current_dir(&dir), "");
    // One that names no web library is told what is looked for.
    fs::write(dir.join("mix.lock"), "%{\n}\n").unwrap();
    let ran = init().expect(2);
    assert!(
        ran.stderr
            .contains("an Elixir project a mix.lock that names phoenix, bandit or plug_cowboy"),
        "{ran:#?}"
    );

    fs::write(
        dir.join("mix.lock"),
        "%{\n  \"phoenix\": {:hex, :phoenix, \"1.8.19\"},\n}\n",
    )
    .unwrap();
    // Of a tool the project uses: no Python lockfile is offered.
    fs::write(dir.join("requirements.txt"), "mkdocs\n").unwrap();
    let ran = init().expect(0);
    assert!(ran.stdout.contains("mix.lock names phoenix"), "{ran:#?}");
    assert_eq!(ran.stderr, "");
    let text = fs::read_to_string(dir.join("openseat.toml")).unwrap();
    let file = ProjectFile::parse(&text).unwrap();
    assert_eq!(file.space.content_type, "elixir");
    assert!(file.runtime.is_empty(), "{text}");
}

/// Every file below `dir` with its text, but for `openseat.toml`.
fn texts_of(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut found = std::collections::BTreeMap::new();
    let mut dirs = vec![dir.to_owned()];
    while let Some(next) = dirs.pop() {
        for entry in fs::read_dir(next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path != dir.join("openseat.toml") {
                found.insert(path.display().to_string(), fs::read(&path).unwrap());
            }
        }
    }
    found
}

/// What `mix phx.new shop` writes, as far as `init` reads it.
const SHOP_CONFIG: &str = r#"# General application configuration
import Config

config :shop,
  ecto_repos: [Shop.Repo]

# Configure the endpoint
# config :old, OldWeb.Endpoint, url: [host: "localhost"]
config :shop, ShopWeb.Endpoint,
  url: [host: "localhost"],
  adapter: Bandit.PhoenixAdapter

config :shop, Shop.Mailer, adapter: Swoosh.Adapters.Local
"#;

const SHOP_RUNTIME: &str = r#"import Config

config :shop, ShopWeb.Endpoint, http: [port: String.to_integer(System.get_env("PORT", "4000"))]

if config_env() == :prod do
  host = System.get_env("PHX_HOST") || "example.com"
  config :shop, ShopWeb.Endpoint, url: [host: host, port: 443, scheme: "https"]
end
"#;

/// The lines of the project that `mix phx.new shop` makes.
const SHOP_LINES: &str = r#"
if socket = System.get_env("OPENSEAT_SOCKET") do
  config :shop, ShopWeb.Endpoint,
    http: [ip: {:local, socket}, port: 0],
    server: true
end
"#;

/// An Elixir project whose `mix.lock` names these packages.
fn mix_project(home: &Home, name: &str, packages: &[&str], files: &[(&str, &str)]) -> PathBuf {
    let dir = home.project(name);
    let mut lock = "%{\n".to_owned();
    for package in packages {
        lock += &format!("  \"{package}\": {{:hex, :{package}, \"1.0.0\"}},\n");
    }
    fs::write(dir.join("mix.exs"), "defmodule Shop.MixProject do\nend\n").unwrap();
    fs::write(dir.join("mix.lock"), lock + "}\n").unwrap();
    for (path, text) in files {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    dir
}

/// Runs `init --type elixir` with more arguments, and checks that it wrote
/// `openseat.toml` and nothing else.
fn init_elixir(home: &Home, dir: &Path, more: &[&str]) -> common::Ran {
    let before = texts_of(dir);
    let ran = run(
        home.command()
            .args(["init", "--force", "--type", "elixir", "--name", "shop"])
            .args(more)
            .current_dir(dir),
        "",
    )
    .expect(0);
    assert_eq!(ran.stderr, "");
    assert_eq!(texts_of(dir), before, "a file of the project changed");
    let text = fs::read_to_string(dir.join("openseat.toml")).unwrap();
    assert!(text.contains("type = \"elixir\""), "{text}");
    ran
}

#[test]
fn init_offers_elixir_and_prints_the_lines() {
    let mock = Mock::start(|r| {
        r.is("POST", "/api/v1/content-types/detect").then(|| {
            let matches = vec![DetectMatch {
                content_type: "elixir".into(),
                reason: "mix.lock names phoenix".into(),
                priority: 0,
            }];
            Reply::Json(
                200,
                serde_json::to_value(DetectResponse { matches }).unwrap(),
            )
        })
    });
    let home = Home::new();
    let files = [
        ("config/config.exs", SHOP_CONFIG),
        ("config/runtime.exs", SHOP_RUNTIME),
    ];
    let dir = mix_project(&home, "shop", &["bandit", "phoenix"], &files);
    let before = texts_of(&dir);
    let ran = run(home.signed_in(&mock).arg("init").current_dir(&dir), "").expect(0);
    assert_eq!(ran.stderr, "");
    assert!(ran.stdout.contains(SHOP_LINES), "{}", ran.stdout);
    assert!(
        ran.stdout.contains("at the end of config/runtime.exs"),
        "{}",
        ran.stdout
    );
    assert!(!ran.stdout.contains("example"), "{}", ran.stdout);
    assert_eq!(texts_of(&dir), before, "a file of the project changed");
    let text = fs::read_to_string(dir.join("openseat.toml")).unwrap();
    let file = ProjectFile::parse(&text).unwrap();
    assert_eq!(file.space.content_type, "elixir");

    // For a program: the lines are in the result, which stays JSON.
    let ran = init_elixir(&home, &dir, &["--json"]);
    let value: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();
    assert_eq!(value["socket_lines"], SHOP_LINES.trim_start());
    let note = value["socket_note"].as_str().unwrap();
    assert!(note.contains("at the end of config/runtime.exs"), "{note}");
    assert!(!note.contains("example"), "{note}");
    // Another type has nothing of it.
    let ran = run(
        home.command()
            .args(["init", "--force", "--type", "static", "--json"])
            .current_dir(&dir),
        "",
    )
    .expect(0);
    assert!(!ran.stdout.contains("socket_lines"), "{}", ran.stdout);
}

#[test]
fn init_says_nothing_where_the_lines_are_there() {
    let home = Home::new();
    let with = format!("{SHOP_RUNTIME}{SHOP_LINES}");
    let config = ("config/config.exs", SHOP_CONFIG);
    let files = [config, ("config/runtime.exs", with.as_str())];
    let dir = mix_project(&home, "shop", &["phoenix"], &files);
    let ran = init_elixir(&home, &dir, &[]);
    assert!(!ran.stdout.contains("OPENSEAT_SOCKET"), "{}", ran.stdout);
    let ran = init_elixir(&home, &dir, &["--json"]);
    assert!(!ran.stdout.contains("socket_lines"), "{}", ran.stdout);

    // Lines that are comments do nothing.
    let comment = format!("{SHOP_RUNTIME}{}", SHOP_LINES.replace('\n', "\n# "));
    fs::write(dir.join("config/runtime.exs"), comment).unwrap();
    let ran = init_elixir(&home, &dir, &[]);
    assert!(ran.stdout.contains(SHOP_LINES), "{}", ran.stdout);
    let trailing = format!("{SHOP_RUNTIME}x = 1 # not OPENSEAT_SOCKET yet\n");
    fs::write(dir.join("config/runtime.exs"), trailing).unwrap();
    let ran = init_elixir(&home, &dir, &[]);
    assert!(ran.stdout.contains(SHOP_LINES), "{}", ran.stdout);
}

/// The settings of `mix phx.new shop --database sqlite3`, the part about the
/// database.
const SHOP_SQLITE: &str = r#"
if config_env() == :prod do
  database_path =
    System.get_env("DATABASE_PATH") ||
      raise """
      environment variable DATABASE_PATH is missing.
      For example: /etc/shop/shop.db
      """

  config :shop, Shop.Repo, database: database_path
end
"#;

const DATABASE_LINES: &str = r#"
  database_path =
    System.get_env("DATABASE_PATH") ||
      Path.join(System.fetch_env!("OPENSEAT_DATA_DIR"), "app.db")
"#;

/// A generated project with SQLite stops at start when nobody names the file.
#[test]
fn init_says_where_the_file_of_a_database_goes() {
    let home = Home::new();
    let config = ("config/config.exs", SHOP_CONFIG);
    let settings = format!("{SHOP_RUNTIME}{SHOP_SQLITE}{SHOP_LINES}");
    let files = [config, ("config/runtime.exs", settings.as_str())];
    let dir = mix_project(&home, "shop", &["ecto_sqlite3", "phoenix"], &files);
    let out = init_elixir(&home, &dir, &[]).stdout;
    // The lines for the socket are there already: these are said alone.
    assert!(out.contains(DATABASE_LINES), "{out}");
    assert!(out.contains("In config/runtime.exs"), "{out}");
    assert!(out.contains("every version of the space keeps"), "{out}");
    assert!(!out.contains("OPENSEAT_SOCKET"), "{out}");
    let ran = init_elixir(&home, &dir, &["--json"]);
    let value: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();
    assert_eq!(value["database_lines"], &DATABASE_LINES[1..]);
    let note = value["database_note"].as_str().unwrap();
    assert!(note.contains("config/runtime.exs"), "{note}");
    assert!(value.get("socket_lines").is_none(), "{value}");

    // The older name of the file, and both kinds of lines.
    let older = format!("{SHOP_RUNTIME}{SHOP_SQLITE}");
    fs::remove_file(dir.join("config/runtime.exs")).unwrap();
    fs::write(dir.join("config/releases.exs"), &older).unwrap();
    let out = init_elixir(&home, &dir, &[]).stdout;
    assert!(out.contains("In config/releases.exs"), "{out}");
    let socket = out.find(SHOP_LINES).unwrap_or_else(|| panic!("{out}"));
    assert!(socket < out.find(DATABASE_LINES).unwrap(), "{out}");

    // Another database, a file that names the directory, and one that does
    // not read the variable but in a comment.
    let named = older.replace(
        "/etc/shop/shop.db",
        "#{System.get_env(\"OPENSEAT_DATA_DIR\")}",
    );
    let comment = format!("{SHOP_RUNTIME}# System.get_env(\"DATABASE_PATH\")\n");
    for (name, database, text) in [
        ("postgres", "postgrex", older.as_str()),
        ("named", "ecto_sqlite3", named.as_str()),
        ("comment", "ecto_sqlite3", comment.as_str()),
    ] {
        let files = [config, ("config/runtime.exs", text)];
        let dir = mix_project(&home, name, &[database, "phoenix"], &files);
        let out = init_elixir(&home, &dir, &[]).stdout;
        assert!(!out.contains("DATABASE_PATH"), "{name}: {out}");
        assert!(out.contains(SHOP_LINES), "{name}: {out}");
        let out = init_elixir(&home, &dir, &["--json"]).stdout;
        assert!(!out.contains("database_lines"), "{name}: {out}");
    }
}

const IN_A_MODULE: &str = "A module of the project names `OPENSEAT_SOCKET`. \
                           If it already listens there, change nothing.";

/// That a module names the variable does not say that it listens there.
#[test]
fn init_prints_the_lines_where_only_a_module_names_the_socket() {
    let home = Home::new();
    let module =
        "defmodule Shop.Health do\n  def at, do: System.get_env(\"OPENSEAT_SOCKET\")\nend\n";
    let files = [
        ("config/config.exs", SHOP_CONFIG),
        ("config/runtime.exs", SHOP_RUNTIME),
        ("lib/shop/health.ex", module),
    ];
    let dir = mix_project(&home, "shop", &["phoenix"], &files);
    let out = init_elixir(&home, &dir, &[]).stdout;
    let said = out.find(IN_A_MODULE).unwrap_or_else(|| panic!("{out}"));
    assert!(said < out.find(SHOP_LINES).unwrap(), "{out}");
    assert!(!out.contains("health"), "{out}");

    // A module of a package says nothing about the project.
    fs::create_dir_all(dir.join("deps/x/lib")).unwrap();
    fs::rename(dir.join("lib/shop/health.ex"), dir.join("deps/x/lib/x.ex")).unwrap();
    let out = init_elixir(&home, &dir, &[]).stdout;
    assert!(!out.contains(IN_A_MODULE), "{out}");
    assert!(out.contains(SHOP_LINES), "{out}");
}

/// Mix reads `config/releases.exs` only while there is no
/// `config/runtime.exs`: making one would drop the project's settings.
#[test]
fn init_names_releases_exs_where_the_release_reads_that() {
    let home = Home::new();
    let files = [
        ("config/config.exs", SHOP_CONFIG),
        ("config/releases.exs", SHOP_RUNTIME),
    ];
    let dir = mix_project(&home, "shop", &["phoenix"], &files);
    let out = init_elixir(&home, &dir, &[]).stdout;
    // It reads `PHX_HOST`, so the lines are without the address.
    assert!(out.contains(SHOP_LINES), "{out}");
    assert!(out.contains("at the end of config/releases.exs"), "{out}");
    assert!(!out.contains("runtime.exs"), "{out}");

    let with = format!("{SHOP_RUNTIME}{SHOP_LINES}");
    fs::write(dir.join("config/releases.exs"), &with).unwrap();
    let out = init_elixir(&home, &dir, &[]).stdout;
    assert!(!out.contains("OPENSEAT_SOCKET"), "{out}");

    // With both, Mix reads `runtime.exs` alone.
    fs::write(dir.join("config/runtime.exs"), SHOP_RUNTIME).unwrap();
    let out = init_elixir(&home, &dir, &[]).stdout;
    assert!(out.contains(SHOP_LINES), "{out}");
    assert!(out.contains("at the end of config/runtime.exs"), "{out}");
}

#[test]
fn init_says_when_runtime_exs_is_left_out() {
    let home = Home::new();
    let files = [
        ("config/config.exs", SHOP_CONFIG),
        ("config/runtime.exs", SHOP_RUNTIME),
        (".gitignore", "/config/runtime.exs\n"),
    ];
    let dir = mix_project(&home, "shop", &["phoenix"], &files);
    let out = init_elixir(&home, &dir, &[]).stdout;
    assert!(
        out.contains("config/runtime.exs is left out by an ignore rule"),
        "{out}"
    );
    assert!(!out.contains("make one"), "{out}");
    assert!(out.contains(SHOP_LINES), "{out}");
}

#[test]
fn init_says_when_releases_exs_is_left_out() {
    const LEFT_OUT: &str = "config/releases.exs is left out by an ignore rule, and the \
                            application would start without its settings: remove the rule from \
                            .gitignore or .openseatignore.";
    let home = Home::new();
    let config = ("config/config.exs", SHOP_CONFIG);
    let releases = ("config/releases.exs", SHOP_RUNTIME);
    let rule = (".gitignore", "/config/*s.exs\n");
    let dir = mix_project(&home, "shop", &["phoenix"], &[config, releases, rule]);
    let out = init_elixir(&home, &dir, &[]).stdout;
    assert!(out.contains(LEFT_OUT), "{out}");
    assert!(!out.contains("make one"), "{out}");
    assert!(!out.contains("runtime.exs"), "{out}");
    // The file is read for it: it has the address already.
    assert!(out.contains(SHOP_LINES), "{out}");

    // Mix reads `runtime.exs` alone when it is there, so that one is named.
    fs::write(dir.join("config/runtime.exs"), SHOP_RUNTIME).unwrap();
    fs::write(dir.join(".gitignore"), "/config/*e*.exs\n").unwrap();
    let out = init_elixir(&home, &dir, &[]).stdout;
    assert!(
        out.contains("config/runtime.exs is left out by an ignore rule"),
        "{out}"
    );
    assert!(!out.contains("releases.exs"), "{out}");
}

/// The lines of a Plug project go into its code, and it needs its settings all
/// the same.
#[test]
fn init_says_it_to_a_plug_project_too() {
    let settings = "import Config\n";
    for name in ["config/runtime.exs", "config/releases.exs"] {
        let home = Home::new();
        let dir = mix_project(&home, "shop", &["bandit"], &[(name, settings)]);
        let out = init_elixir(&home, &dir, &[]).stdout;
        assert!(!out.contains("ignore rule"), "{name}: {out}");
        fs::write(dir.join(".gitignore"), format!("/{name}\n")).unwrap();
        let out = init_elixir(&home, &dir, &[]).stdout;
        assert!(
            out.contains(&format!(
                "{name} is left out by an ignore rule, and the application would start without \
                 its settings: remove the rule from .gitignore or .openseatignore.\n"
            )),
            "{name}: {out}"
        );
        assert!(out.contains("children = [{Bandit, "), "{name}: {out}");
        assert!(!out.contains("add them at its end"), "{name}: {out}");
    }
}

/// Files that are not read: nothing of them is taken, and nothing fails.
#[test]
fn init_takes_nothing_from_a_settings_file_it_cannot_read() {
    let home = Home::new();
    let outside = home.project("outside");
    let with = format!("{SHOP_CONFIG}{SHOP_RUNTIME}{SHOP_LINES}");
    fs::write(outside.join("x.exs"), &with).unwrap();
    let large = format!("{with}# {}\n", "x".repeat(1024 * 1024));
    let odd = [with.as_bytes(), b"# \xff\xfe\n"].concat();
    type Write<'a> = &'a dyn Fn(&Path);
    let writes: [(&str, Write); 3] = [
        ("large", &|to| fs::write(to, &large).unwrap()),
        ("not UTF-8", &|to| fs::write(to, &odd).unwrap()),
        #[cfg(unix)]
        ("a link", &|to| {
            std::os::unix::fs::symlink(outside.join("x.exs"), to).unwrap()
        }),
        #[cfg(not(unix))]
        ("large", &|to| fs::write(to, &large).unwrap()),
    ];
    for (case, write) in writes {
        for name in ["config/config.exs", "config/runtime.exs"] {
            let dir = home.project("shop");
            fs::create_dir_all(dir.join("config")).unwrap();
            fs::write(dir.join("mix.lock"), "%{\n  \"phoenix\": {},\n}\n").unwrap();
            for (path, text) in [
                ("config/config.exs", SHOP_CONFIG),
                ("config/runtime.exs", SHOP_RUNTIME),
            ] {
                let path = dir.join(path);
                let _ = fs::remove_file(&path);
                if path == dir.join(name) {
                    write(&path);
                } else {
                    fs::write(&path, text).unwrap();
                }
            }
            let out = init_elixir(&home, &dir, &[]).stdout;
            assert!(out.contains("OPENSEAT_SOCKET"), "{case}, {name}: {out}");
            let names_shown = name != "config/config.exs";
            assert_eq!(
                out.contains("ShopWeb"),
                names_shown,
                "{case}, {name}: {out}"
            );
        }
    }
}

/// Names that are not there, or are not plain names, are never printed.
#[test]
fn init_prints_example_names_where_the_project_shows_none() {
    let long = format!("config :shop, {}.Endpoint, a: 1\n", "A".repeat(100_000));
    let odd = [
        None,
        Some("import Config\n"),
        // In an umbrella project the names may be in the applications.
        Some("import_config \"../apps/*/config/config.exs\"\n"),
        Some("config :\"sh\u{1b}[31mop\", ShopWeb.Endpoint, a: 1\n"),
        Some("config :sh\u{1b}[31mop, ShopWeb.Endpoint, a: 1\n"),
        Some("config :shop, Shop\u{1b}]0;x\u{7}Web.Endpoint, a: 1\n"),
        Some("config :shop, Shöp\u{202E}Web.Endpoint, a: 1\n"),
        Some("config :shop, @endpoint, a: 1\n"),
        Some(long.as_str()),
        // Two of them: which one is served is not known.
        Some("config :shop, ShopWeb.Endpoint, a: 1\nconfig :shop, AdminWeb.Endpoint, a: 1\n"),
        Some("config :shop, ShopWeb.Endpoint, a: 1\nconfig :shop, ShopWeb.AdminEndpoint, a: 1\n"),
    ];
    for config in odd {
        let home = Home::new();
        let mut files = vec![("config/runtime.exs", SHOP_RUNTIME)];
        files.extend(config.map(|text| ("config/config.exs", text)));
        let dir = mix_project(&home, "shop", &["phoenix"], &files);
        let out = init_elixir(&home, &dir, &[]).stdout;
        let case = config.map(|c| c.chars().take(80).collect::<String>());
        assert!(
            out.contains("  config :hello, HelloWeb.Endpoint,\n"),
            "{case:?}: {out}"
        );
        assert!(out.contains("`:hello` and `HelloWeb.Endpoint` are examples"));
        assert!(out.len() < 2000, "{case:?}: {} bytes", out.len());
        let strange = |c: char| (c.is_control() && c != '\n') || !c.is_ascii();
        assert!(!out.contains(strange), "{case:?}: {out:?}");
        assert!(!out.contains("ShopWeb"), "{case:?}: {out}");
    }
}

/// The settings an umbrella project is generated with do not read `PHX_HOST`,
/// and without it LiveView refuses the visitors' WebSocket.
#[test]
fn init_adds_the_address_where_the_project_does_not_read_it() {
    let home = Home::new();
    let files = [
        (
            "config/config.exs",
            "import Config\nconfig :shop_web,\n  ShopWeb.Endpoint,\n  a: 1\n",
        ),
        ("config/runtime.exs", "import Config\n# PHX_HOST\n"),
        (
            "apps/shop_web/mix.exs",
            "defmodule ShopWeb.MixProject do\nend\n",
        ),
    ];
    let dir = mix_project(&home, "shop", &["phoenix"], &files);
    let out = init_elixir(&home, &dir, &[]).stdout;
    let lines = r#"
if socket = System.get_env("OPENSEAT_SOCKET") do
  config :shop_web, ShopWeb.Endpoint,
    http: [ip: {:local, socket}, port: 0],
    url: [host: System.get_env("PHX_HOST"), port: 443, scheme: "https"],
    server: true
end
"#;
    assert!(out.contains(lines), "{out}");

    // A project from before `config/runtime.exs`: the file has to be made.
    fs::remove_file(dir.join("config/runtime.exs")).unwrap();
    let out = init_elixir(&home, &dir, &[]).stdout;
    assert!(out.contains(lines), "{out}");
    assert!(
        out.contains("There is no config/runtime.exs") && out.contains("`import Config`"),
        "{out}"
    );
}

/// A Plug project has no endpoint: its own code starts the web server.
#[test]
fn init_prints_other_lines_for_a_plug_project() {
    let home = Home::new();
    let bandit = "{Bandit, [plug: Hello.Router] ++ listen}";
    let cowboy = "{Plug.Cowboy, scheme: :http, plug: Hello.Router, options: listen}";
    for (package, child, other) in [("bandit", bandit, cowboy), ("plug_cowboy", cowboy, bandit)] {
        let files = [("lib/shop.ex", "# OPENSEAT_SOCKET\ndefmodule Shop do\nend\n")];
        let dir = mix_project(&home, package, &["plug", package], &files);
        let out = init_elixir(&home, &dir, &[]).stdout;
        assert!(out.contains(child), "{package}: {out}");
        assert!(!out.contains(other), "{package}: {out}");
        assert!(
            out.contains("[ip: {:local, socket}, port: 0]"),
            "{package}: {out}"
        );
        assert!(!out.contains("Endpoint"), "{package}: {out}");

        // Its code may do that already.
        let code = "defmodule Shop do\n  def at, do: System.get_env(\"OPENSEAT_SOCKET\")\nend\n";
        fs::write(dir.join("lib/shop.ex"), code).unwrap();
        let out = init_elixir(&home, &dir, &[]).stdout;
        assert!(out.contains(IN_A_MODULE), "{package}: {out}");
        assert!(out.contains(child), "{package}: {out}");
        let ran = init_elixir(&home, &dir, &["--json"]);
        let value: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();
        let note = value["socket_note"].as_str().unwrap();
        for part in [IN_A_MODULE, "starts its web server", "`Hello.Router`"] {
            assert!(note.contains(part), "{package}: {note}");
        }
        // Its settings may read the variable instead.
        let settings = "import Config\nconfig :shop, socket: System.get_env(\"OPENSEAT_SOCKET\")\n";
        fs::create_dir_all(dir.join("config")).unwrap();
        fs::write(dir.join("config/runtime.exs"), settings).unwrap();
        let out = init_elixir(&home, &dir, &[]).stdout;
        assert!(!out.contains("socket"), "{package}: {out}");
    }
}

/// A server older than the types for Rust finds nothing in a Cargo project,
/// which has the manifest already.
#[test]
fn init_says_what_is_missing_when_no_type_fits() {
    let mock = Mock::start(|r| {
        r.is("POST", "/api/v1/content-types/detect")
            .then(|| Reply::Json(200, serde_json::json!({"matches": []})))
    });
    let home = Home::new();
    let dir = home.project("hello");
    let init = || {
        let ran = run(home.signed_in(&mock).arg("init").current_dir(&dir), "").expect(2);
        assert!(ran.stderr.contains("no installed content type fits"));
        assert!(ran.stderr.contains("openseat init --type"), "{ran:#?}");
        assert!(!dir.join("openseat.toml").exists());
        ran.stderr
    };
    const NEEDS: &str = "a Rust project a Cargo.toml";
    const NO_TYPE: &str = "This server has no type for a Rust project; it may be older";
    let stderr = init();
    assert!(stderr.contains(NEEDS), "{stderr}");
    assert!(!stderr.contains(NO_TYPE), "{stderr}");
    fs::write(dir.join("Cargo.toml"), "[package]\nname = \"hello\"\n").unwrap();
    let stderr = init();
    assert!(stderr.contains(NO_TYPE), "{stderr}");
    assert!(!stderr.contains(NEEDS), "{stderr}");
}

/// Without the server no type is guessed for a Cargo project.
#[test]
fn init_does_not_guess_the_type_of_a_cargo_project() {
    let home = Home::new();
    let dir = home.project("hello");
    fs::write(dir.join("Cargo.toml"), "[dependencies]\naxum = \"0.8\"\n").unwrap();
    let ran = run(home.command().arg("init").current_dir(&dir), "").expect(2);
    assert!(ran.stderr.contains("--type"), "{ran:#?}");
    assert!(!dir.join("openseat.toml").exists());
}

#[test]
fn init_says_when_cargo_lock_is_missing() {
    let home = Home::new();
    let dir = home.project("hello");
    fs::write(dir.join("Cargo.toml"), "[package]\nname = \"hello\"\n").unwrap();
    let init = |content_type: &str| {
        let ran = run(
            home.command()
                .args(["init", "--force", "--type", content_type])
                .current_dir(&dir),
            "",
        )
        .expect(0);
        let text = fs::read_to_string(dir.join("openseat.toml")).unwrap();
        let file = ProjectFile::parse(&text).unwrap();
        assert_eq!(file.space.content_type, content_type);
        ran.stderr
    };
    for content_type in ["rust", "script-rust"] {
        let stderr = init(content_type);
        assert!(stderr.starts_with("warning: "), "{stderr}");
        assert!(stderr.contains("cargo generate-lockfile"), "{stderr}");
    }
    // A project of another type may have a manifest too.
    for content_type in ["static", "fastapi", "acme-rust"] {
        assert_eq!(init(content_type), "", "{content_type}");
    }
    fs::write(dir.join("Cargo.lock"), "version = 4\n").unwrap();
    assert_eq!(init("rust"), "");
    fs::write(dir.join(".gitignore"), "Cargo.lock\n").unwrap();
    let stderr = init("rust");
    assert!(stderr.contains("ignore rule"), "{stderr}");
}

/// Puts a program named `uv` first on the path. It records its arguments
/// and writes the lockfile, as uv would.
#[cfg(unix)]
fn fake_uv(home: &Home) -> std::ffi::OsString {
    use std::os::unix::fs::PermissionsExt;
    let bin = home.project("bin");
    let script = bin.join("uv");
    fs::write(
        &script,
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'uv 0.0.0'; exit 0; fi\n\
         printf '%s\\n' \"$@\" > uv-args.txt\necho 'lock-version = \"1.0\"' > pylock.toml\n",
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let mut path = std::ffi::OsString::from(&bin);
    path.push(":/usr/bin:/bin");
    path
}

#[cfg(unix)]
#[test]
fn init_offers_to_lock_a_requirements_file_with_uv_and_runs_it_only_on_yes() {
    let home = Home::new();
    let path = fake_uv(&home);
    let dir = home.project("dash");
    fs::write(dir.join("requirements.txt"), "streamlit>=1.40\npandas\n").unwrap();
    fs::write(dir.join("app.py"), "import streamlit\n").unwrap();
    fs::write(dir.join(".python-version"), "3.12.7\n").unwrap();

    // Declined: the file is written, uv is not run, and the command is shown.
    let ran = run(
        home.command()
            .env("PATH", &path)
            .arg("init")
            .current_dir(&dir),
        "n\n",
    )
    .expect(0);
    assert!(
        ran.stderr
            .contains("uv pip compile requirements.txt --universal"),
        "{ran:#?}"
    );
    assert!(!dir.join("uv-args.txt").exists() && !dir.join("pylock.toml").exists());
    // The type, entry point and interpreter come from the project's files.
    let file = ProjectFile::parse(&fs::read_to_string(dir.join("openseat.toml")).unwrap()).unwrap();
    assert_eq!(file.space.content_type, "streamlit");
    assert_eq!(file.runtime["entrypoint"], "app.py");
    assert_eq!(file.runtime["python"], "3.12");

    // Accepted with --yes: uv gets exactly the documented arguments.
    run(
        home.command()
            .env("PATH", &path)
            .args(["init", "--force", "--yes"])
            .current_dir(&dir),
        "",
    )
    .expect(0);
    assert_eq!(
        fs::read_to_string(dir.join("uv-args.txt"))
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        [
            "pip",
            "compile",
            "requirements.txt",
            "--universal",
            "--generate-hashes",
            "-o",
            "pylock.toml",
            "--format",
            "pylock.toml"
        ]
    );
    assert!(dir.join("pylock.toml").exists());

    // With a lockfile present nothing is offered.
    fs::remove_file(dir.join("uv-args.txt")).unwrap();
    let ran = run(
        home.command()
            .env("PATH", &path)
            .args(["init", "--force", "--yes"])
            .current_dir(&dir),
        "",
    )
    .expect(0);
    assert!(!dir.join("uv-args.txt").exists(), "{ran:#?}");
}

#[cfg(unix)]
#[test]
fn init_says_how_to_lock_when_uv_is_not_installed() {
    let home = Home::new();
    let dir = home.project("dash");
    fs::write(dir.join("requirements.txt"), "fastapi\n").unwrap();
    let empty = home.project("empty-bin");
    let ran = run(
        home.command()
            .env("PATH", &empty)
            .arg("init")
            .current_dir(&dir),
        "",
    )
    .expect(0);
    assert!(ran.stderr.contains("Install uv"), "{ran:#?}");
    assert!(
        fs::read_to_string(dir.join("openseat.toml"))
            .unwrap()
            .contains("fastapi")
    );
}

// ---- the bundle ----

fn bundle_to(home: &Home, dir: &Path, name: &str) -> (common::Ran, Vec<u8>) {
    let out = home.path().join(name);
    let ran = run(
        home.command()
            .arg("deploy")
            .arg(dir)
            .arg("--output")
            .arg(&out),
        "",
    );
    let bytes = fs::read(&out).unwrap_or_default();
    (ran, bytes)
}

#[test]
fn a_bundle_leaves_out_ignored_files_and_is_the_same_for_the_same_tree() {
    let home = Home::new();
    let dir = fastapi_project(&home);
    for d in [
        ".git",
        ".venv/lib",
        "pkg/__pycache__",
        "out",
        "renv/library",
    ] {
        fs::create_dir_all(dir.join(d)).unwrap();
    }
    fs::write(dir.join(".git/config"), "x").unwrap();
    fs::write(dir.join(".venv/lib/x.py"), "x").unwrap();
    fs::write(dir.join("pkg/__pycache__/m.pyc"), "x").unwrap();
    fs::write(dir.join("pkg/m.py"), "x").unwrap();
    fs::write(dir.join("renv/library/p"), "x").unwrap();
    fs::write(dir.join("out/report.html"), "x").unwrap();
    fs::write(dir.join("notes.md"), "x").unwrap();
    fs::write(dir.join(".env"), format!("API_KEY={SECRET_VALUE}\n")).unwrap();
    fs::write(dir.join(".gitignore"), "out/\n").unwrap();
    fs::write(dir.join(".openseatignore"), "*.md\n").unwrap();

    let (ran, first) = bundle_to(&home, &dir, "one.tar.gz");
    let ran = ran.expect(0);
    assert_eq!(
        archive_names(&first),
        [
            ".gitignore",
            ".openseatignore",
            "main.py",
            "openseat.toml",
            "pkg/m.py",
            "uv.lock"
        ]
    );
    // The file that looks like a secret is named; its content is not shown.
    assert!(ran.stderr.contains("Left out .env"), "{ran:#?}");
    assert!(!ran.all().contains(SECRET_VALUE));

    std::thread::sleep(std::time::Duration::from_millis(1100));
    fs::write(dir.join("main.py"), "app = None\n").unwrap();
    let (_, second) = bundle_to(&home, &dir, "two.tar.gz");
    assert_eq!(first, second, "the bytes depend on a file's time");
}

#[cfg(unix)]
#[test]
fn a_link_out_of_the_project_is_refused_and_one_inside_is_kept() {
    let home = Home::new();
    let dir = fastapi_project(&home);
    fs::write(home.path().join("outside.txt"), "private").unwrap();
    std::os::unix::fs::symlink("main.py", dir.join("alias.py")).unwrap();
    let (ran, bytes) = bundle_to(&home, &dir, "ok.tar.gz");
    ran.expect(0);
    assert!(archive_names(&bytes).contains(&"alias.py".to_owned()));

    for target in ["../outside.txt", "/etc/passwd"] {
        let link = dir.join("leak");
        std::os::unix::fs::symlink(target, &link).unwrap();
        let (ran, bytes) = bundle_to(&home, &dir, "bad.tar.gz");
        let ran = ran.expect(1);
        assert!(bytes.is_empty(), "a bundle was written");
        assert!(ran.stderr.contains("deploy.bundle_rejected"), "{ran:#?}");
        assert!(ran.stderr.contains("leak"), "{ran:#?}");
        fs::remove_file(&link).unwrap();
    }
}

/// A Cargo project with its `target/`, whose file has `runtime` as its
/// `[runtime]`.
fn cargo_project(home: &Home, runtime: &str) -> std::path::PathBuf {
    let dir = home.project("demo");
    fs::write(
        dir.join("openseat.toml"),
        format!(
            "schema_version = 1\n\n[space]\nname = \"demo\"\ntype = \"rust\"\n\n[runtime]\n{runtime}"
        ),
    )
    .unwrap();
    fs::write(dir.join("Cargo.toml"), "[package]\nname = \"hello\"\n").unwrap();
    fs::create_dir_all(dir.join("target/release/deps")).unwrap();
    fs::write(dir.join("target/release/hello"), "program").unwrap();
    fs::write(dir.join("target/release/deps/hello-1"), "x").unwrap();
    dir
}

const NAMES_PROGRAM: &str = "binary = \"target/release/hello\"\n";

/// RS-30: the one file `[runtime] binary` names goes into the archive,
/// though it is in `target/`, an ignore rule names it and it is larger than
/// what is sent otherwise.
#[cfg(unix)]
#[test]
fn a_program_of_120_mib_is_in_the_bundle_and_the_rest_of_target_is_not() {
    use std::os::unix::fs::PermissionsExt;
    const SIZE: u64 = 120 * 1024 * 1024;
    let home = Home::new();
    let dir = cargo_project(&home, NAMES_PROGRAM);
    fs::write(dir.join(".gitignore"), "/target\n").unwrap();
    // Sparse: it takes no space on the disk.
    let program = fs::File::create(dir.join("target/release/hello")).unwrap();
    program.set_len(SIZE).unwrap();
    program
        .set_permissions(fs::Permissions::from_mode(0o755))
        .unwrap();

    let (ran, bytes) = bundle_to(&home, &dir, "one.tar.gz");
    let ran = ran.expect(0);
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]));
    let sent: Vec<_> = archive
        .entries()
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            let path = e.path().unwrap().to_string_lossy().into_owned();
            (path, e.size(), e.header().mode().unwrap())
        })
        .collect();
    let names: Vec<_> = sent.iter().map(|(path, ..)| path.as_str()).collect();
    assert_eq!(
        names,
        [
            ".gitignore",
            "Cargo.toml",
            "openseat.toml",
            "target/release/hello"
        ]
    );
    assert_eq!((sent[3].1, sent[3].2), (SIZE, 0o755));
    assert!(!ran.stderr.contains("larger than"), "{ran:#?}");
    assert!(
        ran.stderr
            .contains("Left out target/, except target/release/hello"),
        "{ran:#?}"
    );
}

/// The Hub makes both directories itself, whatever the bundle holds.
#[test]
fn an_elixir_upload_leaves_out_deps_and_build() {
    let home = Home::new();
    let files = [
        ("deps/phoenix/mix.exs", "x"),
        ("_build/prod/lib/x.beam", "x"),
        ("apps/a/priv/deps/x", "x"),
        ("apps/a/_build/x", "x"),
        ("priv/static/assets/app.js", "x"),
        ("notes.md", "x"),
        // It cannot bring back what the server leaves out too, but it can
        // send the finished assets that Phoenix's own rules leave out.
        (".openseatignore", "*.md\n!deps/\n!/priv/static/assets/\n"),
        (".gitignore", "/_build/\n/priv/static/assets/\n"),
        // A crash dump may hold secrets.
        ("erl_crash.dump", "x"),
        ("apps/a/erl_crash.dump", "x"),
        (".elixir_ls/build/x", "x"),
        ("apps/a/.elixir_ls/x", "x"),
    ];
    let dir = mix_project(&home, "shop", &["phoenix"], &files);
    let write = |content_type: &str| {
        let text =
            format!("schema_version = 1\n\n[space]\nname = \"shop\"\ntype = \"{content_type}\"\n");
        fs::write(dir.join("openseat.toml"), text).unwrap();
    };
    write("elixir");
    let (ran, bytes) = bundle_to(&home, &dir, "one.tar.gz");
    let ran = ran.expect(0);
    let elixir = [
        ".gitignore",
        ".openseatignore",
        "apps/a/.elixir_ls/x",
        "apps/a/_build/x",
        "apps/a/priv/deps/x",
        "mix.exs",
        "mix.lock",
        "openseat.toml",
        "priv/static/assets/app.js",
    ];
    assert_eq!(archive_names(&bytes), elixir);
    assert!(
        ran.stderr
            .contains("Left out _build/, deps/, .elixir_ls/ and erl_crash.dump: "),
        "{ran:#?}"
    );

    // For another type they are directories like others.
    fs::remove_file(dir.join(".gitignore")).unwrap();
    write("static");
    let (ran, bytes) = bundle_to(&home, &dir, "two.tar.gz");
    let ran = ran.expect(0);
    let names = archive_names(&bytes);
    for name in [
        "deps/phoenix/mix.exs",
        "_build/prod/lib/x.beam",
        ".elixir_ls/build/x",
        "erl_crash.dump",
    ] {
        assert!(names.contains(&name.to_owned()), "{names:?}");
    }
    assert!(!ran.stderr.contains("Left out _build"), "{ran:#?}");
}

/// Two umbrella projects may share the packages through a link, which the
/// server would refuse.
#[cfg(unix)]
#[test]
fn an_elixir_upload_leaves_out_a_link_to_the_packages_too() {
    let home = Home::new();
    let toml = "schema_version = 1\n\n[space]\nname = \"shop\"\ntype = \"elixir\"\n";
    let dir = mix_project(&home, "shop", &["phoenix"], &[("openseat.toml", toml)]);
    let shared = home.project("shared");
    std::os::unix::fs::symlink(&shared, dir.join("deps")).unwrap();
    let (ran, bytes) = bundle_to(&home, &dir, "one.tar.gz");
    let ran = ran.expect(0);
    assert_eq!(
        archive_names(&bytes),
        ["mix.exs", "mix.lock", "openseat.toml"]
    );
    assert!(ran.stderr.contains("Left out deps/: "), "{ran:#?}");
}

#[test]
fn a_named_program_that_is_missing_stops_the_deploy_before_anything_is_sent() {
    let mock = Mock::start(|_| None);
    let home = Home::new();
    let dir = cargo_project(&home, NAMES_PROGRAM);
    fs::remove_file(dir.join("target/release/hello")).unwrap();
    let ran = run(home.signed_in(&mock).arg("deploy").current_dir(&dir), "").expect(2);
    assert!(ran.stderr.contains("`target/release/hello`"), "{ran:#?}");
    assert!(ran.stderr.contains("[runtime] binary"), "{ran:#?}");
    assert!(mock.requests().is_empty());
}

#[test]
fn a_cargo_project_without_its_lockfile_is_warned_before_the_upload() {
    let id = BundleId::new();
    let mock = Mock::start(move |r| {
        if r.is("GET", "/api/v1/spaces/demo") {
            let mut space = space(1, None);
            space.content_type = "rust".into();
            return json(200, &space);
        }
        if r.is("POST", "/api/v1/spaces/demo/bundles") {
            let bundle = Bundle {
                id,
                content_hash: "ab".repeat(32),
                existing: false,
            };
            return json(201, &bundle);
        }
        // The upload is all this test is about.
        r.is("POST", "/api/v1/spaces/demo/deployments")
            .then(|| error(ErrorCode::DeployInProgress, "Busy.").unwrap())
    });
    let home = Home::new();
    let dir = cargo_project(&home, "");
    // With `--json` the progress is on the same stream, which shows the order.
    let mut command = home.signed_in(&mock);
    let ran = run(command.args(["deploy", "--json"]).current_dir(&dir), "").expect(1);
    let warning = ran.stderr.find("warning: ").expect("no warning");
    assert!(
        ran.stderr[warning..].contains("cargo generate-lockfile"),
        "{ran:#?}"
    );
    // It is a warning: the upload follows.
    assert!(warning < ran.stderr.find("upload ").unwrap(), "{ran:#?}");

    fs::write(dir.join("Cargo.lock"), "version = 4\n").unwrap();
    fs::write(dir.join(".gitignore"), "Cargo.lock\n").unwrap();
    let (ran, _) = bundle_to(&home, &dir, "ignored.tar.gz");
    let ran = ran.expect(0);
    assert!(ran.stderr.contains("warning: "), "{ran:#?}");
    assert!(ran.stderr.contains("ignore rule"), "{ran:#?}");

    // A finished program is not built, so it needs no lockfile.
    let home = Home::new();
    let (ran, _) = bundle_to(&home, &cargo_project(&home, NAMES_PROGRAM), "p.tar.gz");
    let ran = ran.expect(0);
    assert!(!ran.stderr.contains("warning: "), "{ran:#?}");
}

/// `binary` is a word anybody may use for a setting: only the Hub's own Rust
/// types take it for a program.
#[test]
fn a_setting_named_binary_of_another_type_names_no_file_to_send() {
    let end = succeeded();
    let result = end.clone();
    let mock = deploy_mock(true, end, move |_, _| {
        Reply::Sse(frames(&[DeploymentLogEvent::Result(result.clone())], false))
    });
    let home = Home::new();
    let dir = fastapi_project(&home);
    let project = fs::read_to_string(dir.join("openseat.toml")).unwrap();
    for value in ["fast", "../elsewhere", "target/release/hello"] {
        fs::write(
            dir.join("openseat.toml"),
            format!("{project}\n[runtime]\nbinary = \"{value}\"\n"),
        )
        .unwrap();
        run(home.signed_in(&mock).arg("deploy").current_dir(&dir), "").expect(0);
        let (ran, bytes) = bundle_to(&home, &dir, "one.tar.gz");
        ran.expect(0);
        assert_eq!(
            archive_names(&bytes),
            ["main.py", "openseat.toml", "uv.lock"]
        );
    }
}

/// The rules for Rust are for the types `rust` and `script-rust`. A project
/// of another type may have a `Cargo.toml`: its documentation is what Cargo
/// wrote below `target/`, or its Python package has a part in Rust.
#[test]
fn a_project_of_another_type_with_a_cargo_manifest_is_bundled_as_before() {
    for (content_type, rust) in [
        ("static", false),
        ("fastapi", false),
        ("acme-rust", false),
        ("rust", true),
        ("script-rust", true),
    ] {
        let home = Home::new();
        let dir = cargo_project(&home, "");
        let project = fs::read_to_string(dir.join("openseat.toml")).unwrap();
        fs::write(
            dir.join("openseat.toml"),
            project.replace("\"rust\"", &format!("\"{content_type}\"")),
        )
        .unwrap();
        fs::remove_dir_all(dir.join("target/release")).unwrap();
        fs::create_dir_all(dir.join("target/doc")).unwrap();
        fs::write(dir.join("target/doc/index.html"), "x").unwrap();
        let (ran, bytes) = bundle_to(&home, &dir, "one.tar.gz");
        let ran = ran.expect(0);
        let mut names = vec!["Cargo.toml", "openseat.toml"];
        if rust {
            assert!(ran.stderr.contains("warning: "), "{ran:#?}");
            assert!(ran.stderr.contains("Left out target/"), "{ran:#?}");
        } else {
            names.push("target/doc/index.html");
            assert_eq!(ran.stderr, "", "{content_type}");
        }
        assert_eq!(archive_names(&bytes), names, "{content_type}");
    }
}

#[test]
fn deploy_checks_the_project_file_before_anything_is_sent() {
    let mock = Mock::start(|_| None);
    let home = Home::new();
    let dir = home.project("demo");
    // No project file.
    let ran = run(home.signed_in(&mock).arg("deploy").current_dir(&dir), "").expect(2);
    assert!(ran.stderr.contains("openseat init"), "{ran:#?}");
    // A misspelt key.
    fs::write(
        dir.join("openseat.toml"),
        "schema_version = 1\n[space]\nname = \"demo\"\ntype = \"fastapi\"\n[capacity]\nmax_instance = 2\n",
    )
    .unwrap();
    let ran = run(home.signed_in(&mock).arg("deploy").current_dir(&dir), "").expect(1);
    assert!(ran.stderr.contains("plan.invalid_project_file"), "{ran:#?}");
    assert!(ran.stderr.contains("max_instance"), "{ran:#?}");
    assert!(mock.requests().is_empty());
}

// ---- deploy ----

fn phase(name: Phase, status: PhaseStatus) -> DeploymentLogEvent {
    DeploymentLogEvent::Phase(PhaseEvent {
        name,
        status,
        duration_ms: (status != PhaseStatus::Started).then_some(1500),
    })
}

fn line(text: &str) -> DeploymentLogEvent {
    DeploymentLogEvent::Line(LineEvent {
        stream: LogStream::Stdout,
        text: text.into(),
    })
}

fn frames(events: &[DeploymentLogEvent], numbered: bool) -> Vec<SseFrame> {
    events
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let mut frame = e.to_frame();
            if numbered {
                frame.id = Some((i + 1).to_string());
            }
            frame
        })
        .collect()
}

/// A server for one deployment of the space `demo`. `log` answers the nth
/// request for the deployment's log.
fn deploy_mock(
    exists: bool,
    end: ResultEvent,
    log: impl Fn(usize, &Recorded) -> Reply + Send + Sync + 'static,
) -> Mock {
    let id = DeploymentId::new();
    let bundle_id = BundleId::new();
    let created = Arc::new(AtomicBool::new(exists));
    let log_calls = Arc::new(AtomicUsize::new(0));
    let deployment = move |state: DeploymentState, error: Option<ErrorBody>| Deployment {
        id,
        space: "demo".parse().unwrap(),
        bundle_id: Some(bundle_id),
        foreign_bundle_id: None,
        keep_settings: false,
        run_id: None,
        source: None,
        state,
        phase: error.as_ref().and_then(|e| e.phase),
        version: (state == DeploymentState::Succeeded).then_some(5),
        error,
        user: "alice".into(),
        trigger: Default::default(),
        created_at: ts(),
        finished_at: None,
        warnings: Vec::new(),
        image: None,
    };
    Mock::start(move |r| {
        let log_path = format!("/api/v1/deployments/{id}/log");
        if r.is("GET", "/api/v1/spaces/demo") {
            if !created.load(Ordering::SeqCst) {
                return None;
            }
            return json(200, &space(1, exists.then_some(4)));
        }
        if r.is("POST", "/api/v1/spaces") {
            let request: CreateSpace = r.json();
            assert_eq!(request.name.as_str(), "demo");
            assert_eq!(request.content_type, "fastapi");
            created.store(true, Ordering::SeqCst);
            return json(201, &space(1, None));
        }
        if r.is("POST", "/api/v1/spaces/demo/bundles") {
            assert_eq!(r.header("content-type"), Some("application/gzip"));
            assert!(archive_names(&r.body).contains(&"openseat.toml".to_owned()));
            return json(
                201,
                &Bundle {
                    id: bundle_id,
                    content_hash: "ab".repeat(32),
                    existing: false,
                },
            );
        }
        if r.is("POST", "/api/v1/spaces/demo/deployments") {
            let request: CreateDeployment = r.json();
            assert_eq!(request.bundle_id, Some(bundle_id));
            if !request.wait && end.state == DeploymentState::Cancelled {
                return error(
                    ErrorCode::DeployInProgress,
                    "Another deployment of demo is in progress.",
                );
            }
            return json(202, &deployment(DeploymentState::Planning, None));
        }
        if r.is("GET", &log_path) {
            assert_eq!(r.query, "follow=true");
            assert_eq!(r.header("accept"), Some("text/event-stream"));
            return Some(log(log_calls.fetch_add(1, Ordering::SeqCst), r));
        }
        if r.is("GET", &format!("/api/v1/deployments/{id}")) {
            return json(200, &deployment(end.state, end.error.clone()));
        }
        None
    })
}

fn succeeded() -> ResultEvent {
    ResultEvent {
        state: DeploymentState::Succeeded,
        error: None,
    }
}

/// RS9: `--clean-build` beside `--keep-settings`, a field that an older server
/// does not get, and a clearing that asks nothing and takes the space of the
/// directory.
#[test]
fn the_words_of_the_command_line_for_the_cache() {
    let mock = deploy_mock(true, succeeded(), |_, _| {
        Reply::Sse(frames(&[DeploymentLogEvent::Result(succeeded())], false))
    });
    let home = Home::new();
    let dir = fastapi_project(&home);
    for (options, sent) in [
        (&["--clean-build", "--keep-settings"][..], [true, true]),
        (&["--clean-build"], [true, false]),
        (&[], [false, false]),
    ] {
        let mut command = home.signed_in(&mock);
        let command = command.arg("deploy").args(options).current_dir(&dir);
        run(command, "").expect(0);
        let calls = mock.calls("POST", "/api/v1/spaces/demo/deployments");
        let body: serde_json::Value = calls.last().unwrap().json();
        let given = ["clean_build", "keep_settings"].map(|key| body.get(key).is_some());
        assert_eq!(given, sent, "{options:?}: {body}");
    }

    let cleared = CacheCleared {
        generation: 3,
        freed_bytes: 5 << 20,
        serving_from_cache: true,
        deploying_from_cache: false,
    };
    let answer = cleared.clone();
    let mock = Mock::start(move |r| {
        r.is("POST", "/api/v1/spaces/demo/cache/clear")
            .then(|| json(200, &answer))
            .flatten()
    });
    let mut command = home.signed_in(&mock);
    let ran = run(command.args(["cache", "clear"]).current_dir(&dir), "").expect(0);
    assert!(ran.stdout.contains("`demo` is cleared"), "{ran:#?}");
    assert!(ran.stdout.contains("deploy again"), "{ran:#?}");
    let named = ["cache", "clear", "--space", "demo", "--json"];
    let ran = run(home.signed_in(&mock).args(named), "").expect(0);
    assert_eq!(ran.parse::<CacheCleared>(), cleared);
}

#[test]
fn a_deployment_that_succeeds_prints_its_phases_and_the_address() {
    let events = vec![
        phase(Phase::Plan, PhaseStatus::Started),
        phase(Phase::Plan, PhaseStatus::Succeeded),
        phase(Phase::Restore, PhaseStatus::Started),
        line("Resolved 12 packages"),
        phase(Phase::Restore, PhaseStatus::Succeeded),
        phase(Phase::Start, PhaseStatus::Succeeded),
        phase(Phase::Activate, PhaseStatus::Succeeded),
        DeploymentLogEvent::Result(succeeded()),
    ];
    let mock = deploy_mock(false, succeeded(), move |_, _| {
        Reply::Sse(frames(&events, false))
    });
    let home = Home::new();
    let dir = fastapi_project(&home);
    let ran = run(home.signed_in(&mock).arg("deploy").current_dir(&dir), "").expect(0);
    let out = &ran.stdout;
    let at = |needle: &str| {
        out.find(needle)
            .unwrap_or_else(|| panic!("no `{needle}` in {ran:#?}"))
    };
    // The space is created, then the phases in order, then the address.
    let order = [
        at("Created space `demo`"),
        at("upload    done"),
        at("plan      done    1.5s"),
        at("restore   ..."),
        at("| Resolved 12 packages"),
        at("restore   done"),
        at("start     done"),
        at("activate  done"),
        at("version 5"),
        at(URL),
    ];
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{ran:#?}");
    assert!(out.trim_end().ends_with(URL));
    assert_eq!(mock.calls("POST", "/api/v1/spaces").len(), 1);

    // With --json the result is the deployment, alone on standard output.
    let ran = run(
        home.signed_in(&mock)
            .args(["deploy", "--json"])
            .current_dir(&dir),
        "",
    )
    .expect(0);
    let deployment: Deployment = ran.parse();
    assert_eq!(deployment.state, DeploymentState::Succeeded);
    assert_eq!(deployment.version, Some(5));
    assert!(ran.stderr.contains("restore   done"), "{ran:#?}");
    // The space exists now and is not created again.
    assert_eq!(mock.calls("POST", "/api/v1/spaces").len(), 1);
}

#[test]
fn a_deployment_that_fails_prints_phase_code_fault_and_log_and_exits_1() {
    let failure = ErrorBody::from(Error::new(
        ErrorCode::RestorePackageBuildFailed,
        "Building package 'xyz' failed.",
    ))
    .phase(Phase::Restore)
    .log_tail(vec!["gcc: fatal error: Python.h: No such file".into()]);
    let end = ResultEvent {
        state: DeploymentState::Failed,
        error: Some(failure),
    };
    let events = vec![
        phase(Phase::Plan, PhaseStatus::Succeeded),
        phase(Phase::Restore, PhaseStatus::Started),
        line("Building xyz==1.0"),
        phase(Phase::Restore, PhaseStatus::Failed),
        DeploymentLogEvent::Result(end.clone()),
    ];
    let mock = deploy_mock(true, end, move |_, _| Reply::Sse(frames(&events, false)));
    let home = Home::new();
    let dir = fastapi_project(&home);
    let ran = run(home.signed_in(&mock).arg("deploy").current_dir(&dir), "").expect(1);
    assert!(ran.stdout.contains("restore   failed"), "{ran:#?}");
    for part in [
        "phase: restore",
        "code:  restore.package_build_failed",
        "fault: bundle",
        "| gcc: fatal error: Python.h: No such file",
        "Building package 'xyz' failed.",
        "next:",
        "keeps serving",
    ] {
        assert!(ran.stderr.contains(part), "{part}: {ran:#?}");
    }
    assert!(!ran.stdout.contains(URL));
}

#[test]
fn a_failure_without_a_log_tail_shows_the_lines_that_were_streamed() {
    let end = ResultEvent {
        state: DeploymentState::Failed,
        error: Some(
            ErrorBody::from(Error::new(
                ErrorCode::InstanceExitedAtStart,
                "The instance exited.",
            ))
            .phase(Phase::Start),
        ),
    };
    let events = vec![
        phase(Phase::Start, PhaseStatus::Started),
        line("ModuleNotFoundError: No module named 'main'"),
        phase(Phase::Start, PhaseStatus::Failed),
        DeploymentLogEvent::Result(end.clone()),
    ];
    let mock = deploy_mock(true, end, move |_, _| Reply::Sse(frames(&events, false)));
    let home = Home::new();
    let dir = fastapi_project(&home);
    let ran = run(home.signed_in(&mock).arg("deploy").current_dir(&dir), "").expect(1);
    assert!(
        ran.stderr.contains("code:  instance.exited_at_start"),
        "{ran:#?}"
    );
    assert!(ran.stderr.contains("    | ModuleNotFoundError"), "{ran:#?}");
}

fn reconnecting(numbered: bool) {
    let events = vec![
        phase(Phase::Plan, PhaseStatus::Succeeded),
        line("first line"),
        line("second line"),
        phase(Phase::Restore, PhaseStatus::Succeeded),
        DeploymentLogEvent::Result(succeeded()),
    ];
    let mock = deploy_mock(true, succeeded(), move |n, r| {
        let all = frames(&events, numbered);
        match n {
            // The connection ends after two events and half of a third.
            0 => {
                assert_eq!(r.header("last-event-id"), None);
                let mut text: String = all[..2].iter().map(SseFrame::encode).collect();
                text.push_str("event: line\ndata: {\"stream\":\"stdout\",\"te");
                Reply::SseRaw(text)
            }
            // The server begins at the start of the log again.
            _ => {
                assert_eq!(r.header("last-event-id"), numbered.then_some("2"));
                Reply::Sse(all)
            }
        }
    });
    let home = Home::new();
    let dir = fastapi_project(&home);
    let ran = run(home.signed_in(&mock).arg("deploy").current_dir(&dir), "").expect(0);
    for once in [
        "plan      done",
        "first line",
        "second line",
        "restore   done",
    ] {
        assert_eq!(ran.stdout.matches(once).count(), 1, "{once}: {ran:#?}");
    }
    assert!(ran.stdout.contains(URL));
}

#[test]
fn a_log_stream_that_breaks_is_resumed_without_repeating_or_losing_lines() {
    reconnecting(false);
}

#[test]
fn a_log_stream_with_event_ids_is_resumed_from_the_last_id() {
    reconnecting(true);
}

#[test]
fn a_log_that_never_gives_a_result_ends_with_the_deployments_record() {
    let events = vec![phase(Phase::Plan, PhaseStatus::Succeeded)];
    let mock = deploy_mock(true, succeeded(), move |_, _| {
        Reply::Sse(frames(&events, false))
    });
    let home = Home::new();
    let dir = fastapi_project(&home);
    let ran = run(home.signed_in(&mock).arg("deploy").current_dir(&dir), "").expect(0);
    assert_eq!(ran.stdout.matches("plan      done").count(), 1, "{ran:#?}");
    assert!(ran.stdout.contains(URL));
}

#[test]
fn a_deployment_in_progress_is_refused_unless_wait_is_given() {
    // `deploy_mock` refuses a deployment without `wait` when its end state
    // is `cancelled`.
    let end = ResultEvent {
        state: DeploymentState::Cancelled,
        error: None,
    };
    let result = end.clone();
    let mock = deploy_mock(true, end, move |_, _| {
        Reply::Sse(frames(&[DeploymentLogEvent::Result(result.clone())], false))
    });
    let home = Home::new();
    let dir = fastapi_project(&home);
    let ran = run(home.signed_in(&mock).arg("deploy").current_dir(&dir), "").expect(1);
    assert!(ran.stderr.contains("deploy.in_progress"), "{ran:#?}");
    assert!(ran.stderr.contains("--wait"), "{ran:#?}");

    let ran = run(
        home.signed_in(&mock)
            .args(["deploy", "--wait"])
            .current_dir(&dir),
        "",
    )
    .expect(1);
    let calls = mock.calls("POST", "/api/v1/spaces/demo/deployments");
    assert!(calls[1].json::<CreateDeployment>().wait);
    // It was queued and then cancelled: that is a failure with its code.
    assert!(ran.stderr.contains("deploy.cancelled"), "{ran:#?}");
}

/// What `openseat deploy` says when Ctrl-C ends it. The first connection to
/// the log gives these frames and ends; the next one stays open and silent.
#[cfg(unix)]
fn interrupted(first: Vec<SseFrame>) -> String {
    use std::io::Read;
    use std::process::Stdio;
    let mock = deploy_mock(true, succeeded(), move |n, _| match n {
        0 => Reply::Sse(first.clone()),
        _ => Reply::Hang,
    });
    let home = Home::new();
    let dir = fastapi_project(&home);
    let mut child = home
        .signed_in(&mock)
        .arg("deploy")
        .current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Wait until it follows the log.
    let started = std::time::Instant::now();
    let logs = |r: &&Recorded| r.path.ends_with("/log");
    while mock.requests().iter().filter(logs).count() < 2 {
        assert!(
            started.elapsed().as_secs() < 30,
            "the log was never followed"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    std::thread::sleep(std::time::Duration::from_millis(200));
    let killed = std::process::Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let status = child.wait().unwrap();
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(status.code(), Some(130), "{stderr}");
    // Nothing asked the server to cancel.
    assert!(mock.requests().iter().all(|r| !r.path.ends_with("/cancel")));
    stderr
}

#[cfg(unix)]
#[test]
fn interrupting_deploy_leaves_the_deployment_running_and_says_how_to_follow() {
    let events = vec![phase(Phase::Migrate, PhaseStatus::Started)];
    let stderr = interrupted(frames(&events, false));
    assert!(stderr.contains("continues on the server"), "{stderr}");
    assert!(stderr.contains("openseat deploy --follow"), "{stderr}");
    assert!(
        stderr.contains("Cancel it with `openseat deploy --cancel "),
        "{stderr}"
    );
    // It is migrating: what a cancel would leave behind is said.
    assert!(
        stderr.contains(
            "It is migrating the database: after a cancel, a part of the changes may already be \
             in the database, and the Hub does not undo them."
        ),
        "{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn interrupting_a_migration_warns_after_a_status_it_does_not_know() {
    let status = |name: &str, status: &str| {
        SseFrame::json(
            "phase",
            &serde_json::json!({ "name": name, "status": status }),
        )
    };
    const WARNING: &str = "It is migrating the database";
    for (then, warns) in [
        (status("migrate", "paused"), true),
        (status("migrate", "succeeded"), false),
        (status("start", "started"), false),
    ] {
        let stderr = interrupted(vec![status("migrate", "started"), then]);
        assert_eq!(stderr.contains(WARNING), warns, "{stderr}");
    }
}

/// EL5: the migration is a phase with its log lines, and a failure shows the
/// Hub's text whole.
#[test]
fn deploy_shows_the_migration_step() {
    let message = "the migration did not succeed: the run ended with the exit code 1. The previous \
                   version is still active. A part of the changes may already be in the database, \
                   and the Hub does not undo them. Correct the migration and deploy again.";
    let end = ResultEvent {
        state: DeploymentState::Failed,
        error: Some(
            ErrorBody::from(Error::new(ErrorCode::DeployMigrationFailed, message))
                .phase(Phase::Migrate),
        ),
    };
    let events = vec![
        phase(Phase::Restore, PhaseStatus::Succeeded),
        phase(Phase::Migrate, PhaseStatus::Started),
        line("== Running 20261231 Hello.Repo.Migrations.AddNotes.change/0 forward"),
        line("** (Postgrex.Error) relation \"notes\" already exists"),
        phase(Phase::Migrate, PhaseStatus::Failed),
        DeploymentLogEvent::Result(end.clone()),
    ];
    let mock = deploy_mock(true, end, move |_, _| Reply::Sse(frames(&events, false)));
    let home = Home::new();
    let dir = fastapi_project(&home);
    let ran = run(home.signed_in(&mock).arg("deploy").current_dir(&dir), "").expect(1);
    let mut from = 0;
    for part in [
        "restore   done",
        "migrate   ...     (migrating the database)\n",
        "  | == Running 20261231",
        "  | ** (Postgrex.Error) relation \"notes\" already exists\n",
        "migrate   failed",
    ] {
        let at = ran.stdout[from..].find(part);
        from += at.unwrap_or_else(|| panic!("no `{part}` in its place: {ran:#?}")) + part.len();
    }
    for part in [
        &format!("error: deploy.migration_failed: {message}\n")[..],
        "  phase: migrate\n",
        "  fault: bundle",
        "    | ** (Postgrex.Error)",
    ] {
        assert!(ran.stderr.contains(part), "{part}: {ran:#?}");
    }
}

/// A Hub that answers with words this program does not know. `end` is its
/// `result` event and the end of its record.
fn newer_hub(end: serde_json::Value) -> Mock {
    let id = DeploymentId::new();
    let bundle_id = BundleId::new();
    let record = move |state: &str, over: Option<&serde_json::Value>| {
        serde_json::json!({
            "id": id, "space": "demo", "bundle_id": bundle_id, "state": state,
            "phase": "rehearse", "version": over.and_then(|e| e["version"].as_u64()),
            "trigger": "moonlight", "error": over.map(|e| &e["error"]), "user": "alice",
            "created_at": ts(), "finished_at": over.map(|_| ts()), "of_later": { "a": 1 },
        })
    };
    Mock::start(move |r| {
        if r.is("GET", "/api/v1/spaces/demo") {
            return json(200, &space(1, Some(4)));
        }
        if r.is("POST", "/api/v1/spaces/demo/bundles") {
            let content_hash = "ab".repeat(32);
            return json(
                201,
                &Bundle {
                    id: bundle_id,
                    content_hash,
                    existing: false,
                },
            );
        }
        if r.is("POST", "/api/v1/spaces/demo/deployments") {
            return json(202, &record("rehearsing", None));
        }
        if r.is("GET", &format!("/api/v1/deployments/{id}/log")) {
            let frame = |name: &str, data: serde_json::Value| SseFrame::json(name, &data);
            return Some(Reply::Sse(vec![
                frame(
                    "phase",
                    serde_json::json!({ "name": "rehearse", "status": "started" }),
                ),
                frame(
                    "line",
                    serde_json::json!({ "stream": "telemetry", "text": "all is well" }),
                ),
                frame(
                    "phase",
                    serde_json::json!({ "name": "rehearse", "status": "postponed" }),
                ),
                frame("confetti", serde_json::json!({ "colour": 7 })),
                frame("result", end.clone()),
            ]));
        }
        r.is("GET", &format!("/api/v1/deployments/{id}"))
            .then(|| json(200, &record(end["state"].as_str().unwrap(), Some(&end))))
            .flatten()
    })
}

#[test]
fn an_older_client_reads_a_state_it_does_not_know() {
    let home = Home::new();
    let dir = fastapi_project(&home);
    let deploy = |mock: &Mock, args: &[&str]| {
        let mut command = home.signed_in(mock);
        run(command.arg("deploy").args(args).current_dir(&dir), "")
    };

    // Unknown on the way: it goes on, and shows the result.
    let good = serde_json::json!({ "state": "succeeded", "version": 5, "error": null });
    let mock = newer_hub(good);
    let ran = deploy(&mock, &[]).expect(0);
    for part in [
        "rehearse  ...\n",
        "  | all is well\n",
        "rehearse  postponed\n",
        "Deployed `demo`, version 5.\n",
        URL,
    ] {
        assert!(ran.stdout.contains(part), "{part}: {ran:#?}");
    }
    // `--json` and `--detach` keep every word of the Hub.
    let ran = deploy(&mock, &["--json"]).expect(0);
    let shown: serde_json::Value = ran.parse();
    assert_eq!(shown["phase"], "rehearse", "{ran:#?}");
    // But a trigger is `unknown`, as in every list.
    assert_eq!(shown["trigger"], "unknown", "{ran:#?}");
    assert_eq!(shown["of_later"]["a"], 1, "{ran:#?}");
    let ran = deploy(&mock, &["--json", "--detach"]).expect(0);
    assert_eq!(ran.parse::<serde_json::Value>()["state"], "rehearsing");

    // An end of a later release, without a reason: its name is said.
    let mock = newer_hub(serde_json::json!({ "state": "postponed", "error": null }));
    let ran = deploy(&mock, &[]).expect(1);
    assert!(
        ran.stderr.contains(
            "the deployment ended in the state `postponed`, which this `openseat` does not know"
        ),
        "{ran:#?}"
    );

    // A failure whose code and phase are of a later release: nothing is lost.
    let mock = newer_hub(serde_json::json!({ "state": "failed", "error": {
        "code": "rehearse.stage_fright", "message": "The cast ran away.\nCall them back.",
        "fault": "audience", "phase": "rehearse", "log_tail": ["exit, pursued by a bear"],
        "request_id": "r-1",
    } }));
    let ran = deploy(&mock, &[]).expect(1);
    for part in [
        "error: rehearse.stage_fright: The cast ran away.\n    Call them back.\n",
        "  phase: rehearse\n",
        "  code:  rehearse.stage_fright\n",
        "  fault: audience\n",
        "    | exit, pursued by a bear\n",
        "  request id: r-1\n",
        "keeps serving",
    ] {
        assert!(ran.stderr.contains(part), "{part}: {ran:#?}");
    }
    let ran = deploy(&mock, &["--json"]).expect(1);
    let last = ran.stderr.lines().last().unwrap();
    let error: serde_json::Value = serde_json::from_str(last).unwrap();
    assert_eq!(error["error"]["phase"], "rehearse", "{ran:#?}");
}

#[test]
fn a_cancelled_deployment_is_not_called_failed() {
    let message = "the deployment was cancelled during its migration. The previous version is \
                   still active. A part of the changes may already be in the database, and the \
                   Hub does not undo them. The next deployment runs the migration again.";
    let end = ResultEvent {
        state: DeploymentState::Cancelled,
        error: Some(
            ErrorBody::from(Error::new(ErrorCode::DeployCancelled, message)).phase(Phase::Migrate),
        ),
    };
    let result = end.clone();
    let mock = deploy_mock(true, end, move |_, _| {
        Reply::Sse(frames(&[DeploymentLogEvent::Result(result.clone())], false))
    });
    let home = Home::new();
    let dir = fastapi_project(&home);
    let mut command = home.signed_in(&mock);
    let ran = run(command.args(["deploy", "--wait"]).current_dir(&dir), "").expect(1);
    assert!(ran.stderr.contains(message), "{ran:#?}");
    assert!(
        ran.stderr
            .contains("The deployment was cancelled. The version that was active"),
        "{ran:#?}"
    );
    assert!(!ran.stderr.contains("failed"), "{ran:#?}");
}

#[test]
fn deploy_cancel_asks_the_hub_and_says_what_came_of_it() {
    const MIGRATING: &str = "It was migrating the database: a part of the changes may already be \
                             in the database, and the Hub does not undo them.\n";
    let id = DeploymentId::new();
    for (state, phase, says, migrating) in [
        ("queued", None, "is being stopped", false),
        ("restoring", Some("restore"), "is being stopped", false),
        ("migrating", Some("migrate"), "is being stopped", true),
        ("cancelled", Some("migrate"), "is cancelled.\n", true),
        ("cancelled", None, "is cancelled.\n", false),
        (
            "activating",
            Some("activate"),
            "is not cancelled: its version is being activated.\n",
            false,
        ),
        (
            "succeeded",
            None,
            "had ended already: it is `succeeded`.\n",
            false,
        ),
        (
            "failed",
            Some("migrate"),
            "had ended already: it is `failed`.\n",
            false,
        ),
        ("eclipsed", None, "is now `eclipsed`.\n", false),
    ] {
        let sent = serde_json::json!({
            "id": id, "space": "demo", "state": state, "phase": phase, "version": null,
            "error": null, "user": "alice", "created_at": ts(), "finished_at": null,
        });
        let mock = Mock::start(move |r| {
            r.is("POST", &format!("/api/v1/deployments/{id}/cancel"))
                .then(|| json(202, &sent))
                .flatten()
        });
        let home = Home::new();
        let cancel = |more: &[&str]| {
            let mut command = home.signed_in(&mock);
            run(
                command
                    .args(["deploy", "--cancel", &id.to_string()])
                    .args(more),
                "",
            )
        };
        let ran = cancel(&[]).expect(0);
        let begins = format!("Deployment {id} {says}");
        assert!(ran.stdout.starts_with(&begins), "{state}: {ran:#?}");
        assert_eq!(
            ran.stdout.contains(MIGRATING),
            migrating,
            "{state}: {ran:#?}"
        );
        let asked: serde_json::Value = cancel(&["--json"]).expect(0).parse();
        assert_eq!(asked["id"], id.to_string());
        // It goes with nothing that starts or follows a deployment.
        let before = mock.requests().len();
        for other in [
            &["--wait"][..],
            &["--detach"],
            &["--output", "x.tar.gz"],
            &["--follow", &id.to_string()],
            &["--from-source"],
            &["--keep-settings"],
            &["--galaxy", "analytics"],
        ] {
            cancel(other).expect(2);
        }
        assert_eq!(mock.requests().len(), before, "nothing is sent");
    }
}

/// A run as the API gives it, with these words.
fn worded_run(id: RunId, trigger: &str, state: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id, "space": "demo", "version": 3, "trigger": trigger, "retry_of": null,
        "attempt": 1, "requested_by": "alice", "state": state, "exit_code": null,
        "reason": "run.eclipsed", "output_id": null, "created_at": ts(), "started_at": ts(),
        "finished_at": ts(), "params": null, "variant": null, "of_later": true,
    })
}

#[test]
fn a_migration_among_the_runs_is_named_and_unknown_words_are_shown() {
    let (migration, later) = (RunId::new(), RunId::new());
    let mock = Mock::start(move |r| {
        let mine = worded_run(migration, "migrate", "running");
        let new = worded_run(later, "moonlight", "eclipsed");
        if r.is("GET", "/api/v1/spaces/demo/runs") {
            return json(
                200,
                &serde_json::json!({ "items": [mine, new], "next": null }),
            );
        }
        if r.is("POST", &format!("/api/v1/runs/{migration}/cancel")) {
            return json(202, &mine);
        }
        if r.is("GET", &format!("/api/v1/runs/{later}/log")) {
            let data = serde_json::json!({ "state": "eclipsed", "reason": "run.eclipsed", "exit_code": null });
            return Some(Reply::Sse(vec![SseFrame::json("result", &data)]));
        }
        for run in [&mine, &new] {
            if r.is(
                "GET",
                &format!("/api/v1/runs/{}", run["id"].as_str().unwrap()),
            ) {
                return json(200, run);
            }
        }
        None
    });
    let home = Home::new();
    let runs = |args: &[&str]| run(home.signed_in(&mock).arg("runs").args(args), "");
    let ran = runs(&["demo"]).expect(0);
    let rows: Vec<_> = ran.stdout.lines().skip(1).collect();
    assert!(rows[0].contains("  database migration  "), "{ran:#?}");
    assert!(rows[1].contains("  eclipsed  "), "{ran:#?}");
    assert!(rows[1].contains("  unknown  "), "{ran:#?}");
    assert!(rows[1].contains("  run.eclipsed  "), "{ran:#?}");
    let page: serde_json::Value = runs(&["demo", "--json"]).expect(0).parse();
    assert_eq!(page["items"][0]["trigger"], "migrate");
    assert_eq!(page["items"][1]["trigger"], "unknown");
    assert_eq!(page["items"][1]["of_later"], true);

    let ran = runs(&["show", &migration.to_string()]).expect(0);
    assert!(
        ran.stdout.contains("trigger:   database migration\n"),
        "{ran:#?}"
    );
    let ran = runs(&["show", &later.to_string()]).expect(0);
    assert!(ran.stdout.contains("trigger:   unknown\n"), "{ran:#?}");
    assert!(ran.stdout.contains("state:     eclipsed\n"), "{ran:#?}");

    let ran = runs(&["log", &later.to_string(), "--follow"]).expect(1);
    assert!(
        ran.stderr.contains("ended as `eclipsed` (run.eclipsed)"),
        "{ran:#?}"
    );

    // To end the migration is to end its deployment.
    let ran = runs(&["cancel", &migration.to_string()]).expect(0);
    assert!(
        ran.stdout.contains(
            "It is the migration of a deployment, which does not go on without it. A part of the \
             changes may already be in the database, and the Hub does not undo them.\n"
        ),
        "{ran:#?}"
    );
}

/// A time is read as one, so nothing else that the Hub sends in its place
/// reaches the terminal.
#[test]
fn a_time_of_a_run_that_is_none_is_not_printed() {
    let id = RunId::new();
    for field in ["created_at", "started_at", "finished_at", "scheduled_for"] {
        let mut sent = worded_run(id, "api", "succeeded");
        sent[field] = "\u{1b}[2J\u{1b}[31m".into();
        let mock = Mock::start(move |r| {
            r.is("GET", &format!("/api/v1/runs/{id}"))
                .then(|| json(200, &sent))
                .flatten()
        });
        let home = Home::new();
        let id = id.to_string();
        let ran = run(home.signed_in(&mock).args(["runs", "show", &id]), "");
        assert_ne!(ran.code, 0, "{field}: {ran:#?}");
        let all = format!("{}{}", ran.stdout, ran.stderr);
        assert!(!all.contains('\u{1b}'), "{field}: {ran:#?}");
    }
}

/// The error of a deployment that is no object of ours is still said.
#[test]
fn an_error_of_a_deployment_that_is_no_object_is_shown() {
    let home = Home::new();
    let dir = fastapi_project(&home);
    for (error, says) in [
        (
            serde_json::json!("The cast\u{1b}[31m ran away."),
            "ran away.",
        ),
        (serde_json::json!(["gone", 7]), "[\"gone\",7]"),
        (serde_json::json!(7), "7"),
    ] {
        let mock = newer_hub(serde_json::json!({ "state": "failed", "error": error }));
        let ran = run(home.signed_in(&mock).arg("deploy").current_dir(&dir), "").expect(1);
        assert!(ran.stderr.contains("error: unknown: "), "{ran:#?}");
        assert!(ran.stderr.contains(says), "{ran:#?}");
        assert!(ran.stderr.contains("  phase: rehearse"), "{ran:#?}");
        assert!(!ran.stderr.contains('\u{1b}'), "{ran:#?}");
        assert!(!ran.stderr.contains("panicked"), "{ran:#?}");
    }
}

#[test]
fn the_list_of_secrets_ends_with_what_the_hub_provides() {
    let page = |items: Vec<&str>, next: Option<&str>, provided: Vec<String>| SecretList {
        items: items
            .into_iter()
            .map(|name| SecretSummary {
                name: name.into(),
                updated_at: ts(),
            })
            .collect(),
        next: next.map(Into::into),
        provided_by_hub: provided,
    };
    for (provided, last) in [
        (
            vec!["SECRET_KEY_BASE".to_owned()],
            Some("`SECRET_KEY_BASE` is provided by the Hub"),
        ),
        (Vec::new(), None),
    ] {
        let said = provided.clone();
        let mock = Mock::start(move |r| {
            if !r.is("GET", "/api/v1/spaces/demo/secrets") {
                return None;
            }
            if r.query.contains("after=more") {
                return json(200, &page(vec!["TOKEN"], None, provided.clone()));
            }
            json(200, &page(vec!["API_KEY"], Some("more"), provided.clone()))
        });
        let home = Home::new();
        let list = |more: &[&str]| {
            let mut command = home.signed_in(&mock);
            run(
                command.args(["secrets", "list", "-s", "demo"]).args(more),
                "",
            )
            .expect(0)
        };
        let ran = list(&[]);
        assert!(
            ran.stdout.contains("API_KEY") && ran.stdout.contains("TOKEN"),
            "{ran:#?}"
        );
        match last {
            Some(last) => assert_eq!(ran.stdout.lines().last(), Some(last), "{ran:#?}"),
            None => assert!(!ran.stdout.contains("provided"), "{ran:#?}"),
        }
        let listed: SecretList = list(&["--json"]).parse();
        assert_eq!(listed.items.len(), 2);
        assert_eq!(listed.provided_by_hub, said);
    }
}

// ---- operating a space ----

#[test]
fn settings_set_retries_once_when_the_revision_is_stale() {
    let patches = Arc::new(AtomicUsize::new(0));
    let seen = patches.clone();
    let mock = Mock::start(move |r| {
        if r.is("GET", "/api/v1/spaces/demo") {
            // The space moves on between the first read and the second.
            let revision = if seen.load(Ordering::SeqCst) == 0 {
                7
            } else {
                8
            };
            return json(200, &space(revision, Some(4)));
        }
        if r.is("PATCH", "/api/v1/spaces/demo") {
            let update: UpdateSpace = r.json();
            assert_eq!(update.settings.unwrap().capacity.max_instances, Some(5));
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                return error(ErrorCode::ConflictRevision, "The space is at revision 8.");
            }
            assert_eq!(r.header("if-match"), Some("8"));
            let mut updated = space(9, Some(4));
            updated.settings.capacity.max_instances = Some(5);
            return json(200, &updated);
        }
        None
    });
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock).args([
            "settings",
            "set",
            "capacity.max_instances=5",
            "-s",
            "demo",
            "--json",
        ]),
        "",
    )
    .expect(0);
    let updated: Space = ran.parse();
    assert_eq!(updated.revision, 9);
    let sent: Vec<_> = mock
        .calls("PATCH", "/api/v1/spaces/demo")
        .iter()
        .map(|r| r.header("if-match").unwrap().to_owned())
        .collect();
    assert_eq!(sent, ["7", "8"]);
}

#[test]
fn a_second_conflict_is_reported_and_not_retried_for_ever() {
    let mock = Mock::start(|r| {
        if r.is("GET", "/api/v1/spaces/demo") {
            return json(200, &space(7, Some(4)));
        }
        r.is("PATCH", "/api/v1/spaces/demo")
            .then(|| error(ErrorCode::ConflictRevision, "The space changed."))
            .flatten()
    });
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock)
            .args(["settings", "unset", "capacity.max_instances", "-s", "demo"]),
        "",
    )
    .expect(1);
    assert!(ran.stderr.contains("conflict.revision"), "{ran:#?}");
    assert_eq!(mock.calls("PATCH", "/api/v1/spaces/demo").len(), 2);

    // A key that is no setting costs no request.
    let before = mock.requests().len();
    run(
        home.signed_in(&mock)
            .args(["settings", "set", "capacity.nope=1", "-s", "demo"]),
        "",
    )
    .expect(2);
    assert_eq!(mock.requests().len(), before);
}

#[test]
fn a_settings_change_that_replaces_instances_is_followed_to_its_end() {
    let id = ChangeId::new();
    let polls = Arc::new(AtomicUsize::new(0));
    let mock = Mock::start(move |r| {
        if r.is("GET", "/api/v1/spaces/demo") {
            return json(200, &space(7, Some(4)));
        }
        if r.is("PATCH", "/api/v1/spaces/demo") {
            return json(
                202,
                &change(id, ChangeKind::Settings, ChangeState::Starting),
            );
        }
        if r.is("GET", &format!("/api/v1/changes/{id}")) {
            let mut failed = change(id, ChangeKind::Settings, ChangeState::Starting);
            if polls.fetch_add(1, Ordering::SeqCst) > 0 {
                failed.state = ChangeState::Failed;
                failed.error = Some(
                    Error::new(
                        ErrorCode::SettingsNewSpecNotReady,
                        "The new instance did not become ready.",
                    )
                    .into(),
                );
            }
            return json(200, &failed);
        }
        None
    });
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock)
            .args(["settings", "set", "resources.memory=2GiB", "-s", "demo"]),
        "",
    )
    .expect(1);
    assert!(
        ran.stderr.contains("settings.new_spec_not_ready"),
        "{ran:#?}"
    );
}

#[test]
fn a_secret_is_read_from_standard_input_and_never_shown_or_passed_as_an_argument() {
    let id = ChangeId::new();
    let mock = Mock::start(move |r| {
        if r.is("PUT", "/api/v1/spaces/demo/secrets/API_KEY") {
            let request: PutSecret = r.json();
            assert_eq!(request.value, SECRET_VALUE);
            assert!(!request.force);
            return json(202, &change(id, ChangeKind::Secrets, ChangeState::Starting));
        }
        if r.is("GET", &format!("/api/v1/changes/{id}")) {
            return json(
                200,
                &change(id, ChangeKind::Secrets, ChangeState::Succeeded),
            );
        }
        if r.is("GET", "/api/v1/spaces/demo/secrets") {
            return json(
                200,
                &Page::last(vec![SecretSummary {
                    name: "API_KEY".into(),
                    updated_at: ts(),
                }]),
            );
        }
        None
    });
    let home = Home::new();
    // A value as an argument is a usage error: the command has no place
    // for one, so it cannot appear in the process list.
    let ran = run(
        home.signed_in(&mock)
            .args(["secrets", "set", "API_KEY", SECRET_VALUE, "-s", "demo"]),
        "",
    )
    .expect(2);
    assert!(mock.requests().is_empty(), "{ran:#?}");

    let mut command = home.signed_in(&mock);
    command.args(["secrets", "set", "API_KEY", "-s", "demo"]);
    assert!(
        command
            .get_args()
            .all(|a| !a.to_string_lossy().contains(SECRET_VALUE)),
        "the value is among the arguments"
    );
    let ran = run(&mut command, &format!("{SECRET_VALUE}\n")).expect(0);
    assert!(!ran.all().contains(SECRET_VALUE), "{ran:#?}");
    assert!(ran.stdout.contains("API_KEY is set"), "{ran:#?}");

    let ran = run(
        home.signed_in(&mock)
            .args(["secrets", "list", "-s", "demo", "--json"]),
        "",
    )
    .expect(0);
    let page: Page<SecretSummary> = ran.parse();
    assert_eq!(page.items[0].name, "API_KEY");
    assert!(!ran.all().contains(SECRET_VALUE));

    // An empty value and a reserved name are refused here.
    run(
        home.signed_in(&mock)
            .args(["secrets", "set", "API_KEY", "-s", "demo"]),
        "",
    )
    .expect(2);
    let ran = run(
        home.signed_in(&mock)
            .args(["secrets", "set", "OPENSEAT_X", "-s", "demo"]),
        "v\n",
    )
    .expect(1);
    assert!(ran.stderr.contains("settings.reserved_name"), "{ran:#?}");
    // One malformed name is the Hub's error, as before the batch.
    let before = mock.requests().len();
    let ran = run(
        home.signed_in(&mock)
            .args(["secrets", "set", "1BAD", "-s", "demo"]),
        "v\n",
    )
    .expect(1);
    assert!(ran.stderr.contains("settings.invalid"), "{ran:#?}");
    assert_eq!(mock.requests().len(), before);
}

#[test]
fn several_secrets_are_set_in_one_change_one_line_each() {
    let id = ChangeId::new();
    let mock = Mock::start(move |r| {
        if r.is("PUT", "/api/v1/spaces/demo/secrets") {
            let request: SecretBatch = r.json();
            assert_eq!(request.set.len(), 2);
            assert_eq!(request.set["API_KEY"], SECRET_VALUE);
            assert_eq!(request.set["TOKEN"], "second");
            assert!(request.unset.is_empty() && !request.force);
            return json(202, &change(id, ChangeKind::Secrets, ChangeState::Starting));
        }
        if r.is("GET", &format!("/api/v1/changes/{id}")) {
            return json(
                200,
                &change(id, ChangeKind::Secrets, ChangeState::Succeeded),
            );
        }
        None
    });
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock)
            .args(["secrets", "set", "API_KEY", "TOKEN", "-s", "demo"]),
        &format!("{SECRET_VALUE}\nsecond\n"),
    )
    .expect(0);
    assert!(!ran.all().contains(SECRET_VALUE), "{ran:#?}");
    assert!(ran.stdout.contains("API_KEY, TOKEN are set"), "{ran:#?}");
    // One line short is refused before anything is sent.
    let before = mock.requests().len();
    run(
        home.signed_in(&mock)
            .args(["secrets", "set", "API_KEY", "TOKEN", "-s", "demo"]),
        "only-one\n",
    )
    .expect(2);
    assert_eq!(mock.requests().len(), before);
}

#[test]
fn lists_follow_every_page_and_print_the_api_types() {
    let versions: Vec<Version> = (1..=3)
        .rev()
        .map(|number| Version {
            id: VersionId::new(),
            number,
            bundle_id: BundleId::new(),
            active: number == 3,
            interpreter_version: Some("3.12.4".into()),
            source: None,
            trigger: Default::default(),
            created_at: ts(),
            backend: None,
            image: None,
            not_understood: None,
            program: None,
        })
        .collect();
    let expected = versions.clone();
    let mock = Mock::start(move |r| {
        if r.is("GET", "/api/v1/spaces/demo/versions") {
            return match r.query.as_str() {
                "limit=200" => json(
                    200,
                    &Page {
                        items: versions[..2].to_vec(),
                        next: Some("cursor 2".into()),
                    },
                ),
                "limit=200&after=cursor%202" => json(200, &Page::last(versions[2..].to_vec())),
                other => panic!("unexpected query {other}"),
            };
        }
        if r.is("GET", "/api/v1/spaces") {
            let s = space(1, Some(4));
            return json(
                200,
                &Page::last(vec![SpaceSummary {
                    id: s.id,
                    name: s.name,
                    content_type: s.content_type,
                    kind: s.kind,
                    external: None,
                    title: None,
                    owner: s.owner,
                    owner_kind: s.owner_kind,
                    galaxy: s.galaxy,
                    visibility: s.visibility,
                    url: s.url,
                    state: s.state,
                    active_version: s.active_version,
                    updated_at: ts(),
                    owner_id: None,
                    created_at: None,
                    revision: s.revision,
                    my_role: None,
                    my_permissions: Vec::new(),
                }]),
            );
        }
        None
    });
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock)
            .args(["versions", "-s", "demo", "--json"]),
        "",
    )
    .expect(0);
    let page: Page<Version> = ran.parse();
    assert_eq!(page.items, expected);
    assert_eq!(page.next, None);

    let ran = run(home.signed_in(&mock).args(["versions", "-s", "demo"]), "").expect(0);
    assert!(
        ran.stdout.lines().count() == 4 && ran.stdout.contains("active"),
        "{ran:#?}"
    );

    let ran = run(
        home.signed_in(&mock).args(["status", "--all", "--json"]),
        "",
    )
    .expect(0);
    let page: Page<SpaceSummary> = ran.parse();
    assert_eq!(page.items[0].name.as_str(), "demo");
}

#[test]
fn the_space_of_a_command_comes_from_the_project_file() {
    let mock = Mock::start(|r| {
        r.is("GET", "/api/v1/spaces/demo/versions")
            .then(|| Reply::Json(200, serde_json::json!({"items": [], "next": null})))
    });
    let home = Home::new();
    let dir = fastapi_project(&home);
    run(home.signed_in(&mock).arg("versions").current_dir(&dir), "").expect(0);
    // Outside a project the space has to be named.
    let ran = run(home.signed_in(&mock).arg("versions"), "").expect(2);
    assert!(ran.stderr.contains("--space"), "{ran:#?}");
}

#[test]
fn delete_asks_for_the_name_of_the_space() {
    let mock = Mock::start(|r| {
        if r.is("GET", "/api/v1/spaces/demo") {
            return json(200, &space(1, Some(4)));
        }
        r.is("DELETE", "/api/v1/spaces/demo")
            .then_some(Reply::Empty(204))
    });
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock).args(["delete", "-s", "demo"]),
        "demo2\n",
    )
    .expect(2);
    assert!(ran.stderr.contains("nothing was deleted"), "{ran:#?}");
    run(home.signed_in(&mock).args(["delete", "-s", "demo"]), "").expect(2);
    assert!(mock.calls("DELETE", "/api/v1/spaces/demo").is_empty());

    run(
        home.signed_in(&mock).args(["delete", "-s", "demo"]),
        "demo\n",
    )
    .expect(0);
    run(
        home.signed_in(&mock)
            .args(["delete", "-s", "demo", "--yes"]),
        "",
    )
    .expect(0);
    assert_eq!(mock.calls("DELETE", "/api/v1/spaces/demo").len(), 2);
}

/// C126(5): a deletion whose things could not all be removed yet is done;
/// the CLI prints what the Hub says waits, and gives it in `--json`.
#[test]
fn delete_says_what_could_not_be_removed_yet() {
    let message = "space `demo` was deleted, but 1 thing(s) of it could not be removed yet: \
                   its data on `a`: openseat-helper does not answer. The Hub tries again in \
                   its housekeeping until they are gone; `openseat admin status` names them";
    let mock = Mock::start(move |r| {
        if r.is("GET", "/api/v1/spaces/demo") {
            return json(200, &space(1, Some(4)));
        }
        r.is("DELETE", "/api/v1/spaces/demo")
            .then(|| Reply::Json(200, serde_json::json!({ "remains": 1, "message": message })))
    });
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock)
            .args(["delete", "-s", "demo", "--yes"]),
        "",
    )
    .expect(0);
    assert!(
        ran.stdout.contains("Deleted `demo`.") && ran.stdout.contains("openseat admin status"),
        "{ran:#?}"
    );
    let ran = run(
        home.signed_in(&mock)
            .args(["delete", "-s", "demo", "--yes", "--json"]),
        "",
    )
    .expect(0);
    let out: serde_json::Value = serde_json::from_str(&ran.stdout).unwrap();
    assert_eq!(out["deleted"], "demo");
    assert_eq!(out["remains"], 1);
    assert_eq!(out["message"], message);
}

#[test]
fn text_from_the_server_cannot_control_the_terminal() {
    let mock = Mock::start(|r| {
        r.is("GET", "/api/v1/users/me")
            .then(|| error(ErrorCode::AuthForbidden, "No.\x1b[2J\x1b[31m red"))
            .flatten()
    });
    let home = Home::new();
    let ran = run(home.signed_in(&mock).arg("whoami"), "").expect(3);
    assert!(!ran.stderr.contains('\x1b'), "{ran:#?}");
}

#[test]
fn wrong_usage_exits_2() {
    let home = Home::new();
    run(home.command().arg("no-such-command"), "").expect(2);
    run(home.command().args(["rollback", "not-a-number"]), "").expect(2);
    run(
        home.command().args(["access", "grant", "--role", "viewer"]),
        "",
    )
    .expect(2);
    let ran = run(home.command().arg("--version"), "").expect(0);
    assert!(ran.stdout.starts_with("openseat "), "{ran:#?}");
}

#[test]
fn logout_revokes_the_stored_token_and_forgets_it() {
    use openseat_types::api::tokens::{Token, TokenScope};
    use openseat_types::id::TokenId;
    let mine = TokenId::new();
    let token = move |id: TokenId, label: &str| Token {
        id,
        user: "alice".into(),
        label: label.into(),
        scopes: vec![TokenScope::Read, TokenScope::DEPLOY],
        entries: Vec::new(),
        expires_at: ts(),
        last_used_at: None,
        created_at: ts(),
        value: None,
        form: Default::default(),
    };
    let mock = Mock::start(move |r| {
        if r.is("POST", "/api/v1/auth/token") {
            return json(
                200,
                &TokenResponse {
                    id: None,
                    token: TOKEN.into(),
                    expires_at: ts(),
                },
            );
        }
        if r.is("GET", "/api/v1/tokens") {
            return json(
                200,
                &Page::last(vec![
                    token(TokenId::new(), "another"),
                    token(mine, "laptop"),
                ]),
            );
        }
        r.is("DELETE", &format!("/api/v1/tokens/{mine}"))
            .then_some(Reply::Empty(204))
    });
    let home = Home::new();
    run(
        home.command().args([
            "login",
            "--server",
            &mock.url,
            "-u",
            "alice",
            "--password-stdin",
            "--label",
            "laptop",
        ]),
        &format!("{PASSWORD}\n"),
    )
    .expect(0);
    let ran = run(home.command().arg("logout"), "").expect(0);
    assert!(ran.stdout.contains("revoked on the server"), "{ran:#?}");
    assert_eq!(
        mock.calls("DELETE", &format!("/api/v1/tokens/{mine}"))
            .len(),
        1
    );
    let stored = fs::read_to_string(home.config_path()).unwrap();
    assert!(
        !stored.contains(TOKEN) && stored.contains(&mock.url),
        "{stored}"
    );
    run(home.command().arg("whoami"), "").expect(3);
}

#[test]
fn logout_revokes_by_the_id_the_server_gave_at_sign_in() {
    use openseat_types::id::TokenId;
    let mine = TokenId::new();
    // No list of tokens is served: the id from the sign-in is enough,
    // and two tokens with one label cannot be confused.
    let mock = Mock::start(move |r| {
        if r.is("POST", "/api/v1/auth/token") {
            return json(
                200,
                &TokenResponse {
                    id: Some(mine),
                    token: TOKEN.into(),
                    expires_at: ts(),
                },
            );
        }
        r.is("DELETE", &format!("/api/v1/tokens/{mine}"))
            .then_some(Reply::Empty(204))
    });
    let home = Home::new();
    run(
        home.command().args([
            "login",
            "--server",
            &mock.url,
            "-u",
            "alice",
            "--password-stdin",
        ]),
        &format!("{PASSWORD}\n"),
    )
    .expect(0);
    let stored = fs::read_to_string(home.config_path()).unwrap();
    assert!(stored.contains(&mine.to_string()), "{stored}");
    let ran = run(home.command().arg("logout"), "").expect(0);
    assert!(ran.stdout.contains("revoked on the server"), "{ran:#?}");
    assert_eq!(
        mock.calls("DELETE", &format!("/api/v1/tokens/{mine}"))
            .len(),
        1
    );
    assert!(mock.calls("GET", "/api/v1/tokens").is_empty());
    let stored = fs::read_to_string(home.config_path()).unwrap();
    assert!(
        !stored.contains(TOKEN) && !stored.contains(&mine.to_string()),
        "{stored}"
    );
}

#[test]
fn access_is_changed_with_the_revision_that_was_read() {
    use openseat_types::api::PrincipalKind;
    use openseat_types::api::access::{Access, AccessRule, PutAccess};
    let rule = |name: &str, role: &str| AccessRule {
        principal_kind: PrincipalKind::User,
        principal: name.into(),
        role: role.into(),
    };
    let mock = Mock::start(move |r| {
        if r.is("GET", "/api/v1/spaces/demo/access") {
            return json(
                200,
                &Access {
                    visibility: Visibility::Private,
                    rules: vec![rule("bob", "viewer")],
                    galaxy_bound: Vec::new(),
                    every_space_roles: Vec::new(),
                    sources: Vec::new(),
                    revision: 4,
                },
            );
        }
        if r.is("PUT", "/api/v1/spaces/demo/access") {
            assert_eq!(r.header("if-match"), Some("4"));
            let body: PutAccess = r.json();
            return json(
                200,
                &Access {
                    visibility: body.visibility,
                    rules: body.rules,
                    galaxy_bound: Vec::new(),
                    every_space_roles: Vec::new(),
                    sources: Vec::new(),
                    revision: 5,
                },
            );
        }
        None
    });
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock).args([
            "access",
            "grant",
            "--user",
            "bob",
            "--role",
            "collaborator",
            "-s",
            "demo",
            "--json",
        ]),
        "",
    )
    .expect(0);
    let access: Access = ran.parse();
    // The rule of a principal is replaced, not added a second time.
    assert_eq!(access.rules, [rule("bob", "collaborator")]);

    let ran = run(
        home.signed_in(&mock)
            .args(["access", "visibility", "all_users", "-s", "demo"]),
        "",
    )
    .expect(0);
    assert!(ran.stdout.contains("visibility: all_users"), "{ran:#?}");
    // Revoking a rule that does not exist changes nothing.
    let puts = mock.calls("PUT", "/api/v1/spaces/demo/access").len();
    run(
        home.signed_in(&mock)
            .args(["access", "revoke", "--group", "nobody", "-s", "demo"]),
        "",
    )
    .expect(2);
    assert_eq!(mock.calls("PUT", "/api/v1/spaces/demo/access").len(), puts);
}

fn newer_hub_mock() -> Mock {
    use openseat_types::api::access::Access;
    Mock::start(|r| {
        if r.is("GET", "/api/v1/users/carol") {
            let mut raw = serde_json::to_value(user()).unwrap();
            raw["name"] = serde_json::json!("carol");
            raw["role"] = serde_json::json!("log-reader");
            return json(200, &raw);
        }
        if r.is("GET", "/api/v1/spaces/demo/access") {
            let mut raw = serde_json::to_value(Access {
                visibility: Visibility::Private,
                rules: vec![],
                galaxy_bound: Vec::new(),
                every_space_roles: Vec::new(),
                sources: Vec::new(),
                revision: 4,
            })
            .unwrap();
            raw["rules"] = serde_json::json!([
                {"principal_kind": "user", "principal": "carol", "role": "auditor"}
            ]);
            return json(200, &raw);
        }
        if r.is("PUT", "/api/v1/spaces/demo/access") {
            let body: openseat_types::api::access::PutAccess = r.json();
            return json(
                200,
                &Access {
                    visibility: body.visibility,
                    rules: body.rules,
                    galaxy_bound: Vec::new(),
                    every_space_roles: Vec::new(),
                    sources: Vec::new(),
                    revision: 5,
                },
            );
        }
        None
    })
}

#[test]
fn a_role_an_administrator_made_is_shown_by_its_name() {
    let mock = newer_hub_mock();
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock)
            .args(["admin", "users", "show", "carol"]),
        "",
    )
    .expect(0);
    assert!(ran.stdout.contains("role:     log-reader"), "{ran:#?}");
    let ran = run(
        home.signed_in(&mock).args(["access", "show", "-s", "demo"]),
        "",
    )
    .expect(0);
    assert!(
        ran.stdout
            .lines()
            .any(|l| l.contains("carol") && l.trim_end().ends_with("auditor")),
        "{ran:#?}"
    );
}

#[test]
fn access_grant_takes_any_role_name() {
    let mock = newer_hub_mock();
    let home = Home::new();
    // The rule of carol is kept as it was read, and the new rule names a
    // role the command line has never heard of: the Hub decides.
    run(
        home.signed_in(&mock).args([
            "access",
            "grant",
            "--user",
            "bob",
            "--role",
            "log-reader",
            "-s",
            "demo",
        ]),
        "",
    )
    .expect(0);
    let puts = mock.calls("PUT", "/api/v1/spaces/demo/access");
    let body: openseat_types::api::access::PutAccess = puts[0].json();
    let role_of = |who: &str| {
        body.rules
            .iter()
            .find(|r| r.principal == who)
            .map(|r| r.role.clone())
    };
    assert_eq!(role_of("bob").as_deref(), Some("log-reader"));
    assert_eq!(role_of("carol").as_deref(), Some("auditor"));
    // The same for the role of an account.
    run(
        home.signed_in(&mock)
            .args(["admin", "users", "create", "dana", "--role", "log-reader"]),
        "",
    )
    .expect(1);
    let sent: openseat_types::api::users::CreateUser =
        mock.calls("POST", "/api/v1/users")[0].json();
    assert_eq!(sent.role, "log-reader");
}

#[test]
fn logs_events_rollback_and_restart_speak_the_api() {
    use openseat_types::api::logs::{LogLine, LogLines, SpaceEvent};
    use openseat_types::api::versions::ActivateVersion;
    use openseat_types::id::{EventId, InstanceId};
    let id = ChangeId::new();
    let mock = Mock::start(move |r| {
        if r.is("GET", "/api/v1/spaces/demo/logs") {
            assert_eq!(r.query, "since=2026-11-29T12%3A00%3A00.000Z&limit=10");
            return json(
                200,
                &LogLines {
                    items: vec![LogLine {
                        at: ts(),
                        instance: InstanceId::new(),
                        stream: LogStream::Stderr,
                        text: "Traceback (most recent call last)".into(),
                    }],
                },
            );
        }
        if r.is("GET", "/api/v1/spaces/demo/events") {
            return json(
                200,
                &Page::last(vec![SpaceEvent {
                    id: EventId::new(),
                    at: ts(),
                    kind: "deployment.failed".into(),
                    reason: Some(ErrorCode::RestorePackageBuildFailed),
                    actor: Some("alice".into()),
                    actor_gone: false,
                    detail: serde_json::json!({"phase": "restore"}),
                }]),
            );
        }
        if r.is("POST", "/api/v1/spaces/demo/versions/3/activate") {
            let body: ActivateVersion = r.json();
            assert!(body.keep_settings);
            return json(202, &change(id, ChangeKind::Rollback, ChangeState::Queued));
        }
        if r.is("POST", "/api/v1/spaces/demo/restart") {
            assert!(r.body.is_empty());
            return json(202, &change(id, ChangeKind::Restart, ChangeState::Starting));
        }
        if r.is("GET", &format!("/api/v1/changes/{id}")) {
            return json(
                200,
                &change(id, ChangeKind::Rollback, ChangeState::Succeeded),
            );
        }
        None
    });
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock).args([
            "logs",
            "-s",
            "demo",
            "--since",
            "2026-11-29T12:00:00Z",
            "-n",
            "10",
        ]),
        "",
    )
    .expect(0);
    assert!(ran.stdout.contains("stderr Traceback"), "{ran:#?}");
    let ran = run(home.signed_in(&mock).args(["events", "-s", "demo"]), "").expect(0);
    assert!(
        ran.stdout.contains("deployment.failed")
            && ran.stdout.contains("restore.package_build_failed"),
        "{ran:#?}"
    );
    let ran = run(
        home.signed_in(&mock)
            .args(["rollback", "3", "--keep-settings", "-s", "demo"]),
        "",
    )
    .expect(0);
    assert!(ran.stdout.contains("now serves version 3"), "{ran:#?}");
    let ran = run(
        home.signed_in(&mock)
            .args(["restart", "-s", "demo", "--no-wait", "--json"]),
        "",
    )
    .expect(0);
    assert_eq!(ran.parse::<Change>().kind, ChangeKind::Restart);
}

#[test]
fn admin_commands_send_the_request_types() {
    use openseat_types::api::tokens::{CreateToken, Token};
    use openseat_types::api::users::{CreateUser, UpdateUser};
    use openseat_types::id::TokenId;
    let mock = Mock::start(|r| {
        if r.is("POST", "/api/v1/users") {
            let body: CreateUser = r.json();
            assert_eq!(body.role, "publisher");
            let mut created = user();
            created.name = body.name;
            created.one_time_password = Some("one-time-pw".into());
            return json(201, &created);
        }
        if r.is("GET", "/api/v1/users/bob") {
            return json(200, &user());
        }
        if r.is("PATCH", "/api/v1/users/bob") {
            assert_eq!(r.header("if-match"), Some("3"));
            let body: UpdateUser = r.json();
            assert_eq!(body.disabled, Some(true));
            assert_eq!(body.email, Some(None));
            let mut updated = user();
            updated.disabled = true;
            return json(200, &updated);
        }
        if r.is("POST", "/api/v1/tokens") {
            let body: CreateToken = r.json();
            assert_eq!(body.user.as_deref(), Some("ci"));
            assert_eq!(body.scopes, ["deploy:demo"]);
            return json(
                201,
                &Token {
                    id: TokenId::new(),
                    user: "ci".into(),
                    label: body.label,
                    scopes: body.scopes.iter().map(|s| s.parse().unwrap()).collect(),
                    entries: Vec::new(),
                    expires_at: ts(),
                    last_used_at: None,
                    created_at: ts(),
                    value: Some("ost_new_value".into()),
                    form: body.form,
                },
            );
        }
        None
    });
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock)
            .args(["admin", "users", "create", "bob", "--role", "publisher"]),
        "",
    )
    .expect(0);
    assert!(ran.stdout.contains("one-time-pw"), "{ran:#?}");
    let ran = run(
        home.signed_in(&mock).args([
            "admin",
            "users",
            "update",
            "bob",
            "--disable",
            "--no-email",
            "--json",
        ]),
        "",
    )
    .expect(0);
    assert!(ran.parse::<User>().disabled);
    run(
        home.signed_in(&mock)
            .args(["admin", "users", "update", "bob"]),
        "",
    )
    .expect(2);
    let ran = run(
        home.signed_in(&mock).args([
            "admin",
            "tokens",
            "create",
            "--label",
            "ci",
            "--scope",
            "deploy:demo",
            "--user",
            "ci",
        ]),
        "",
    )
    .expect(0);
    assert!(ran.stdout.contains("ost_new_value"), "{ran:#?}");
    // A scope that does not exist is a usage error.
    run(
        home.signed_in(&mock)
            .args(["tokens", "create", "--label", "x", "--scope", "root"]),
        "",
    )
    .expect(2);
    // Deleting asks first.
    run(
        home.signed_in(&mock)
            .args(["admin", "users", "delete", "bob"]),
        "n\n",
    )
    .expect(2);
    assert!(mock.calls("DELETE", "/api/v1/users/bob").is_empty());
}

/// DB-37: the Hub refuses an administrator's change to their own account
/// with `user.self_lockout`; the command prints the code and who can do it.
#[test]
fn an_administrator_who_locks_themselves_out_is_told_to_ask_another_administrator() {
    let mock = Mock::start(move |r| {
        if r.is("PATCH", "/api/v1/users/root") || r.is("DELETE", "/api/v1/users/root") {
            let body = ErrorBody::from(Error::new(
                ErrorCode::UserSelfLockout,
                "An administrator cannot disable, demote or delete their own account.",
            ));
            return Some(Reply::Json(409, serde_json::to_value(body).unwrap()));
        }
        r.is("GET", "/api/v1/users/root")
            .then(|| {
                let mut root = user();
                root.name = "root".into();
                root.role = "admin".into();
                json(200, &root)
            })
            .flatten()
    });
    let home = Home::new();
    for args in [
        &["admin", "users", "update", "root", "--disable"][..],
        &["admin", "users", "update", "root", "--role", "viewer"][..],
        &["admin", "users", "delete", "root", "--yes"][..],
    ] {
        let ran = run(home.signed_in(&mock).args(args), "");
        assert_eq!(ran.code, 1, "{args:?}: {ran:#?}");
        assert!(ran.stderr.contains("user.self_lockout"), "{ran:#?}");
        assert!(ran.stderr.contains("Ask another administrator"), "{ran:#?}");
    }
}

#[test]
fn a_token_for_connect_s_clients_is_asked_for_with_its_form() {
    use openseat_types::api::Page;
    use openseat_types::api::tokens::{CreateToken, Token, TokenForm, TokenScope};
    use openseat_types::id::TokenId;
    let made = |body: &CreateToken| Token {
        id: TokenId::new(),
        user: "alice".into(),
        label: body.label.clone(),
        scopes: body.scopes.iter().map(|s| s.parse().unwrap()).collect(),
        entries: Vec::new(),
        expires_at: body.expires_at.unwrap_or_else(ts),
        last_used_at: None,
        created_at: ts(),
        value: Some("aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09".into()),
        form: body.form,
    };
    let mock = Mock::start(move |r| {
        if r.is("POST", "/api/v1/tokens") {
            let body: CreateToken = r.json();
            assert_eq!(body.form, TokenForm::Connect);
            assert!(body.user.is_none());
            return json(201, &made(&body));
        }
        if r.is("GET", "/api/v1/tokens") {
            let body = CreateToken {
                label: "rstudio".into(),
                scopes: vec!["deploy".to_owned()],
                expires_at: None,
                user: None,
                form: TokenForm::Connect,
            };
            let mut token = made(&body);
            token.value = None;
            return json(
                200,
                &Page {
                    items: vec![token],
                    next: None,
                },
            );
        }
        None
    });
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock).args([
            "tokens",
            "create",
            "--connect",
            "--label",
            "rstudio",
            "--space",
            "demo",
            "--expires",
            "90d",
            "--json",
        ]),
        "",
    )
    .expect(0);
    let token = ran.parse::<Token>();
    assert_eq!(
        token.scopes,
        [
            TokenScope::Read,
            TokenScope::Deploy {
                space: Some("demo".parse().unwrap())
            }
        ]
    );
    // `90d` is a time 90 days from now.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let days = (token.expires_at.as_millis() - now) / 86_400_000;
    assert!((88..=90).contains(&days), "{days}");
    // Without a scope, the Hub gives the default.
    let ran = run(
        home.signed_in(&mock)
            .args(["tokens", "create", "--connect", "--label", "rstudio"]),
        "",
    )
    .expect(0);
    assert!(ran.stdout.contains("API key"), "{ran:#?}");
    // A space only goes with --connect; a token of the Hub's form needs a
    // scope.
    for args in [
        &["tokens", "create", "--label", "x", "--space", "demo"][..],
        &["tokens", "create", "--label", "x"][..],
        &[
            "tokens",
            "create",
            "--connect",
            "--label",
            "x",
            "--expires",
            "soon",
        ][..],
    ] {
        run(home.signed_in(&mock).args(args), "").expect(2);
    }
    let ran = run(home.signed_in(&mock).args(["tokens", "list"]), "").expect(0);
    assert!(ran.stdout.contains("FORM"), "{ran:#?}");
    assert!(ran.stdout.contains("connect"), "{ran:#?}");
}

// ----- sign-in through the browser, and identities -----

mod browser_sign_in {
    use super::common::{Home, Mock, Recorded, Reply, TOKEN, json, meta, run};
    use super::{PASSWORD, ts};
    use openseat_types::api::auth::{TokenRequest, TokenResponse};
    use openseat_types::api::device::{
        DevicePollError, DeviceRequest, DeviceResponse, DeviceTokenError, DeviceTokenRequest,
        DeviceTokenResponse,
    };
    use openseat_types::api::identities::{Identity, LinkIdentity};
    use openseat_types::api::meta::{Meta, ProviderInfo};
    use openseat_types::api::tokens::TokenScope;
    use openseat_types::id::TokenId;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    const DEVICE_CODE: &str = "device-code-0123456789abcdef-never-shown";

    fn with_a_provider() -> Meta {
        Meta {
            providers: vec![ProviderInfo {
                id: "corp".into(),
                name: "Example Corp".into(),
                kind: None,
            }],
            ..meta()
        }
    }

    fn started(r: &Recorded) -> Option<Reply> {
        assert_eq!(r.header("authorization"), None);
        json(
            200,
            &DeviceResponse {
                device_code: DEVICE_CODE.into(),
                user_code: "KDPX-7M2R".into(),
                verification_uri: "https://hub.example.com/auth/device".into(),
                expires_in: 600,
                interval: 1,
            },
        )
    }

    fn pending(error: DevicePollError) -> Option<Reply> {
        json(
            400,
            &DeviceTokenError {
                error,
                error_description: "Not yet.".into(),
            },
        )
    }

    fn granted() -> Option<Reply> {
        json(
            200,
            &DeviceTokenResponse {
                id: TokenId::new(),
                token: TOKEN.into(),
                expires_at: ts(),
                scopes: vec![TokenScope::Read, TokenScope::DEPLOY, TokenScope::RUN],
                user: "alice".into(),
            },
        )
    }

    /// A server with a provider that answers the polls in order.
    fn mock(answers: Vec<fn() -> Option<Reply>>) -> Mock {
        let polls = Arc::new(AtomicUsize::new(0));
        Mock::start_with_meta(with_a_provider(), move |r| {
            if r.is("POST", "/api/v1/auth/device") {
                return started(r);
            }
            if r.is("POST", "/api/v1/auth/device/token") {
                let request: DeviceTokenRequest = r.json();
                assert_eq!(request.device_code, DEVICE_CODE);
                assert_eq!(r.header("authorization"), None);
                let n = polls.fetch_add(1, Ordering::SeqCst);
                return answers.get(n).copied().unwrap_or(granted)();
            }
            None
        })
    }

    #[test]
    fn login_goes_through_the_browser_where_the_server_has_a_provider() {
        let mock = mock(vec![
            || pending(DevicePollError::AuthorizationPending),
            granted,
        ]);
        let home = Home::new();
        let ran = run(
            home.command()
                .args(["login", "--server", &mock.url, "--label", "laptop"]),
            "",
        )
        .expect(0);
        // The page and the code go to the person, on standard error.
        assert!(
            ran.stderr.contains("https://hub.example.com/auth/device"),
            "{ran:#?}"
        );
        assert!(ran.stderr.contains("KDPX-7M2R"), "{ran:#?}");
        assert!(ran.stderr.contains("`laptop`"), "{ran:#?}");
        assert!(ran.stdout.contains("as alice"), "{ran:#?}");
        // Neither the token nor the device code is ever printed.
        assert!(
            !ran.all().contains(TOKEN) && !ran.all().contains(DEVICE_CODE),
            "{ran:#?}"
        );
        let stored = std::fs::read_to_string(home.config_path()).unwrap();
        assert!(stored.contains(TOKEN), "{stored}");

        let starts = mock.calls("POST", "/api/v1/auth/device");
        assert_eq!(starts.len(), 1);
        let request: DeviceRequest = starts[0].json();
        assert_eq!(request.label, "laptop");
        // Without `--admin` the server chooses the scopes.
        assert_eq!(request.scopes, None);
        assert_eq!(mock.calls("POST", "/api/v1/auth/device/token").len(), 2);
        // No password was asked for or sent.
        assert!(mock.calls("POST", "/api/v1/auth/token").is_empty());
    }

    #[test]
    fn login_with_admin_asks_for_the_admin_scope_through_the_browser() {
        let mock = mock(vec![granted]);
        let home = Home::new();
        let ran = run(
            home.command()
                .args(["login", "--server", &mock.url, "--admin"]),
            "",
        )
        .expect(0);
        assert!(ran.stderr.contains("sign in again"), "{ran:#?}");
        let request: DeviceRequest = mock.calls("POST", "/api/v1/auth/device")[0].json();
        assert_eq!(
            request.scopes,
            Some(vec![
                TokenScope::Read,
                TokenScope::DEPLOY,
                TokenScope::RUN,
                TokenScope::Admin
            ])
        );
    }

    #[test]
    fn a_denied_sign_in_fails_and_stores_nothing() {
        let mock = mock(vec![|| pending(DevicePollError::AccessDenied)]);
        let home = Home::new();
        let ran = run(home.command().args(["login", "--server", &mock.url]), "").expect(3);
        assert!(ran.stderr.contains("access_denied"), "{ran:#?}");
        assert!(
            !std::fs::read_to_string(home.config_path())
                .unwrap_or_default()
                .contains("token"),
            "nothing is stored"
        );
        // It does not ask again after the refusal.
        assert_eq!(mock.calls("POST", "/api/v1/auth/device/token").len(), 1);
    }

    #[test]
    fn an_expired_code_fails_and_says_to_start_again() {
        let mock = mock(vec![|| pending(DevicePollError::ExpiredToken)]);
        let home = Home::new();
        let ran = run(home.command().args(["login", "--server", &mock.url]), "").expect(3);
        assert!(ran.stderr.contains("expired"), "{ran:#?}");
        assert!(ran.stderr.contains("openseat login"), "{ran:#?}");
        assert_eq!(mock.calls("POST", "/api/v1/auth/device/token").len(), 1);
    }

    #[test]
    fn slow_down_makes_the_next_poll_wait_five_seconds_longer() {
        let mock = mock(vec![|| pending(DevicePollError::SlowDown), granted]);
        let home = Home::new();
        let began = Instant::now();
        run(home.command().args(["login", "--server", &mock.url]), "").expect(0);
        // One second before the first poll, six before the second.
        assert!(
            began.elapsed() >= Duration::from_secs(7),
            "{:?}",
            began.elapsed()
        );
        assert_eq!(mock.calls("POST", "/api/v1/auth/device/token").len(), 2);
    }

    #[test]
    fn numbers_of_the_server_that_no_clock_can_hold_do_not_break_the_command() {
        // A life of the code beyond what a time can be added to, and no
        // pause at all.
        let polls = Arc::new(AtomicUsize::new(0));
        let mock = Mock::start_with_meta(with_a_provider(), move |r| {
            if r.is("POST", "/api/v1/auth/device") {
                return json(
                    200,
                    &DeviceResponse {
                        device_code: DEVICE_CODE.into(),
                        user_code: "KDPX-7M2R".into(),
                        verification_uri: "https://hub.example.com/auth/device".into(),
                        expires_in: u64::MAX,
                        interval: 0,
                    },
                );
            }
            if r.is("POST", "/api/v1/auth/device/token") {
                return match polls.fetch_add(1, Ordering::SeqCst) {
                    0 => pending(DevicePollError::AuthorizationPending),
                    _ => granted(),
                };
            }
            None
        });
        let home = Home::new();
        let ran = run(home.command().args(["login", "--server", &mock.url]), "").expect(0);
        assert!(ran.stderr.contains("valid for 30 minutes"), "{ran:#?}");
        // The server is reached over plain HTTP here, and the command says so.
        assert!(ran.stderr.contains("is not an https address"), "{ran:#?}");

        // A pause of years is cut to a minute; with a code that lives
        // half a minute, the command gives up at once instead of sleeping.
        let mock = Mock::start_with_meta(with_a_provider(), |r| {
            if r.is("POST", "/api/v1/auth/device") {
                return json(
                    200,
                    &DeviceResponse {
                        device_code: DEVICE_CODE.into(),
                        user_code: "KDPX-7M2R".into(),
                        verification_uri: "https://hub.example.com/auth/device".into(),
                        expires_in: 30,
                        interval: u64::MAX,
                    },
                );
            }
            None
        });
        let began = Instant::now();
        let ran = run(home.command().args(["login", "--server", &mock.url]), "").expect(3);
        assert!(ran.stderr.contains("expired"), "{ran:#?}");
        assert!(
            began.elapsed() < Duration::from_secs(20),
            "{:?}",
            began.elapsed()
        );
        assert!(mock.calls("POST", "/api/v1/auth/device/token").is_empty());
    }

    #[test]
    fn login_with_password_uses_the_password_where_the_server_has_a_provider() {
        let mock = Mock::start_with_meta(with_a_provider(), |r| {
            if r.is("POST", "/api/v1/auth/token") {
                let request: TokenRequest = r.json();
                assert_eq!(request.username, "alice");
                assert_eq!(request.password, PASSWORD);
                return json(
                    200,
                    &TokenResponse {
                        id: None,
                        token: TOKEN.into(),
                        expires_at: ts(),
                    },
                );
            }
            None
        });
        for flags in [
            &["--password", "--password-stdin"][..],
            &["--password-stdin"][..],
        ] {
            let home = Home::new();
            run(
                home.command()
                    .args(["login", "--server", &mock.url, "-u", "alice"])
                    .args(flags),
                &format!("{PASSWORD}\n"),
            )
            .expect(0);
            assert!(
                std::fs::read_to_string(home.config_path())
                    .unwrap()
                    .contains(TOKEN)
            );
        }
        assert!(mock.calls("POST", "/api/v1/auth/device").is_empty());
        assert_eq!(mock.calls("POST", "/api/v1/auth/token").len(), 2);
    }

    fn with_host_accounts() -> Meta {
        Meta {
            providers: vec![
                ProviderInfo {
                    id: "host".into(),
                    name: "This server".into(),
                    kind: Some(openseat_types::config::ProviderKind::Pam),
                },
                ProviderInfo {
                    id: "corp".into(),
                    name: "Example Corp".into(),
                    kind: Some(openseat_types::config::ProviderKind::Oidc),
                },
            ],
            ..meta()
        }
    }

    #[test]
    fn login_with_a_host_account_sends_the_stored_token_along() {
        let mock = Mock::start_with_meta(with_host_accounts(), |r| {
            if r.is("POST", "/api/v1/auth/token") {
                let request: TokenRequest = r.json();
                assert_eq!(request.provider.as_deref(), Some("host"));
                return json(
                    200,
                    &TokenResponse {
                        id: None,
                        token: TOKEN.into(),
                        expires_at: ts(),
                    },
                );
            }
            None
        });
        let home = Home::new();
        for _ in 0..2 {
            run(
                home.command().args([
                    "login",
                    "--server",
                    &mock.url,
                    "-u",
                    "alice",
                    "--provider",
                    "host",
                    "--password-stdin",
                ]),
                &format!("{PASSWORD}\n"),
            )
            .expect(0);
        }
        let sent = mock.calls("POST", "/api/v1/auth/token");
        assert_eq!(sent.len(), 2);
        // The first had no token to send; the second sent the one stored.
        assert_eq!(sent[0].header("authorization"), None);
        assert_eq!(
            sent[1].header("authorization"),
            Some(format!("Bearer {TOKEN}").as_str())
        );
    }

    #[test]
    fn login_refuses_a_host_password_for_plain_http_or_another_kind_of_provider() {
        let mock = Mock::start_with_meta(with_host_accounts(), |_| None);
        let home = Home::new();
        // Not of host accounts, or not there at all: refused before the
        // password is read or sent.
        for id in ["corp", "nowhere"] {
            let ran = run(
                home.command().args([
                    "login",
                    "--server",
                    &mock.url,
                    "-u",
                    "alice",
                    "--provider",
                    id,
                    "--password-stdin",
                ]),
                &format!("{PASSWORD}\n"),
            );
            assert_ne!(ran.code, 0, "{ran:#?}");
            assert!(ran.stderr.contains(id), "{ran:#?}");
        }
        assert!(mock.calls("POST", "/api/v1/auth/token").is_empty());
        // A server on another machine over plain HTTP is refused before it
        // is reached at all.
        let ran = run(
            home.command().args([
                "login",
                "--server",
                "http://hub.example.com",
                "-u",
                "alice",
                "--provider",
                "host",
                "--password-stdin",
            ]),
            &format!("{PASSWORD}\n"),
        );
        assert_ne!(ran.code, 0, "{ran:#?}");
        assert!(ran.stderr.contains("not an https address"), "{ran:#?}");
    }

    #[test]
    fn admin_users_link_unlink_and_identities_speak_the_identities_api() {
        let identity = || Identity {
            id: "identity-1".into(),
            provider: "corp".into(),
            subject: "8f2c1d7e".into(),
        };
        let mock = Mock::start(move |r| {
            if r.is("POST", "/api/v1/users/alice/identities") {
                return json(201, &identity());
            }
            if r.is("GET", "/api/v1/users/alice/identities") {
                return json(200, &vec![identity()]);
            }
            if r.is("DELETE", "/api/v1/users/alice/identities/identity-1") {
                return Some(Reply::Empty(204));
            }
            None
        });
        let home = Home::new();
        let link = [
            "admin",
            "users",
            "link",
            "alice",
            "--provider",
            "corp",
            "--subject",
            "8f2c1d7e",
        ];
        let ran = run(home.signed_in(&mock).args(link), "").expect(0);
        assert!(ran.stdout.contains("signs in as alice"), "{ran:#?}");
        assert!(!ran.stdout.contains("password"), "{ran:#?}");
        let ran = run(
            home.signed_in(&mock).args(link).arg("--remove-password"),
            "",
        )
        .expect(0);
        assert!(ran.stdout.contains("local password is removed"), "{ran:#?}");
        let sent: Vec<LinkIdentity> = mock
            .calls("POST", "/api/v1/users/alice/identities")
            .iter()
            .map(Recorded::json)
            .collect();
        assert_eq!(sent.len(), 2);
        assert_eq!(
            (sent[0].provider.as_str(), sent[0].subject.as_str()),
            ("corp", "8f2c1d7e")
        );
        assert!(!sent[0].remove_password);
        assert!(sent[1].remove_password);

        let ran = run(
            home.signed_in(&mock)
                .args(["admin", "users", "identities", "alice"]),
            "",
        )
        .expect(0);
        assert!(
            ran.stdout.contains("corp") && ran.stdout.contains("8f2c1d7e"),
            "{ran:#?}"
        );

        // Unlinking finds the identity by provider and subject.
        let unlink = |subject: &str| {
            run(
                home.signed_in(&mock).args([
                    "admin",
                    "users",
                    "unlink",
                    "alice",
                    "--provider",
                    "corp",
                    "--subject",
                    subject,
                ]),
                "",
            )
        };
        unlink("8f2c1d7e").expect(0);
        assert_eq!(
            mock.calls("DELETE", "/api/v1/users/alice/identities/identity-1")
                .len(),
            1
        );
        // An identity that is not linked is not deleted.
        let ran = unlink("another").expect(2);
        assert!(ran.stderr.contains("has no identity"), "{ran:#?}");
        assert_eq!(
            mock.calls("DELETE", "/api/v1/users/alice/identities/identity-1")
                .len(),
            1
        );
    }
}

#[test]
fn addresses_are_listed_added_removed_and_made_primary() {
    use openseat_types::api::addresses::{AddAddress, Address, AddressKind};
    let id = ChangeId::new();
    let alias = || Address {
        value: "shop".into(),
        kind: AddressKind::Alias,
        unknown_kind: None,
        primary: false,
        url: "https://shop.apps.example.com/".into(),
        certificate: None,
    };
    let mock = Mock::start(move |r| {
        if r.is("GET", "/api/v1/spaces/demo/addresses") {
            let generated = Address {
                value: "demo".into(),
                kind: AddressKind::Generated,
                unknown_kind: None,
                primary: true,
                url: URL.into(),
                certificate: None,
            };
            return json(200, &vec![generated, alias()]);
        }
        if r.is("POST", "/api/v1/spaces/demo/addresses") {
            let request: AddAddress = r.json();
            if request.value == "taken" {
                return error(
                    ErrorCode::ConflictAddressTaken,
                    "`taken` is the name of another space.",
                );
            }
            assert_eq!(request.value, "shop");
            return json(201, &alias());
        }
        if r.is("DELETE", "/api/v1/spaces/demo/addresses/shop") {
            return Some(Reply::Empty(204));
        }
        if r.is("POST", "/api/v1/spaces/demo/addresses/shop/primary") {
            return json(202, &change(id, ChangeKind::Address, ChangeState::Starting));
        }
        if r.is("GET", &format!("/api/v1/changes/{id}")) {
            return json(
                200,
                &change(id, ChangeKind::Address, ChangeState::Succeeded),
            );
        }
        None
    });
    let home = Home::new();

    let ran = run(
        home.signed_in(&mock).args(["addresses", "list", "demo"]),
        "",
    )
    .expect(0);
    assert!(ran.stdout.contains("ADDRESS"), "{ran:#?}");
    assert!(ran.stdout.contains("generated"), "{ran:#?}");
    assert!(
        ran.stdout.contains("https://shop.apps.example.com/"),
        "{ran:#?}"
    );
    let ran = run(
        home.signed_in(&mock)
            .args(["addresses", "list", "demo", "--json"]),
        "",
    )
    .expect(0);
    let listed: Vec<Address> = ran.parse();
    assert_eq!(listed.len(), 2);
    assert!(listed[0].primary);

    let ran = run(
        home.signed_in(&mock)
            .args(["addresses", "add", "demo", "shop"]),
        "",
    )
    .expect(0);
    assert!(
        ran.stdout
            .contains("also served at https://shop.apps.example.com/"),
        "{ran:#?}"
    );
    // The server's refusal is shown with its code.
    let ran = run(
        home.signed_in(&mock)
            .args(["addresses", "add", "demo", "taken"]),
        "",
    );
    assert_ne!(ran.code, 0);
    assert!(ran.all().contains("conflict.address_taken"), "{ran:#?}");

    let ran = run(
        home.signed_in(&mock)
            .args(["addresses", "remove", "demo", "shop"]),
        "",
    )
    .expect(0);
    assert!(ran.stdout.contains("no longer an address"), "{ran:#?}");
    assert_eq!(
        mock.calls("DELETE", "/api/v1/spaces/demo/addresses/shop")
            .len(),
        1
    );

    let ran = run(
        home.signed_in(&mock)
            .args(["addresses", "set-primary", "demo", "shop"]),
        "",
    )
    .expect(0);
    assert!(ran.stdout.contains("primary address"), "{ran:#?}");
    assert_eq!(mock.calls("GET", &format!("/api/v1/changes/{id}")).len(), 1);

    // What cannot be an address never reaches the server.
    let before = mock.requests().len();
    for bad in ["Shop", "a/b", "..", "-x-"] {
        run(
            home.signed_in(&mock)
                .args(["addresses", "add", "demo", "--", bad]),
            "",
        )
        .expect(2);
        run(
            home.signed_in(&mock)
                .args(["addresses", "remove", "demo", "--", bad]),
            "",
        )
        .expect(2);
    }
    assert_eq!(mock.requests().len(), before);
}

#[test]
fn a_custom_domain_is_added_with_its_kind_and_host_mode_is_explained_first() {
    use openseat_types::api::addresses::{AddAddress, Address, AddressKind};
    use openseat_types::api::meta::ContentMode;
    let domain = || Address {
        value: "sales.apps.example.org".into(),
        kind: AddressKind::Domain,
        unknown_kind: None,
        primary: true,
        url: "https://sales.apps.example.org/".into(),
        certificate: Some(false),
    };
    let mock = Mock::start(move |r| {
        if r.is("GET", "/api/v1/meta") {
            let meta = openseat_types::api::meta::Meta {
                content_mode: ContentMode::Host,
                content_domain: None,
                content_host: Some("apps.example-apps.com".into()),
                ..common::meta()
            };
            return json(200, &meta);
        }
        if r.is("GET", "/api/v1/spaces/demo/addresses") {
            return json(200, &vec![domain()]);
        }
        if r.is("GET", "/api/v1/spaces/fresh/addresses") {
            return json(200, &Vec::<Address>::new());
        }
        if r.is("POST", "/api/v1/spaces/fresh/addresses") {
            let request: AddAddress = r.json();
            assert_eq!(request.value, "sales.apps.example.org");
            assert_eq!(request.kind, Some(AddressKind::Domain));
            return json(201, &domain());
        }
        if r.is(
            "DELETE",
            "/api/v1/spaces/demo/addresses/sales.apps.example.org",
        ) {
            return Some(Reply::Empty(204));
        }
        None
    });
    let home = Home::new();

    let ran = run(
        home.signed_in(&mock).args([
            "addresses",
            "add",
            "fresh",
            "sales.apps.example.org",
            "--domain",
        ]),
        "",
    )
    .expect(0);
    assert!(ran.stderr.contains("answer 404"), "{ran:#?}");
    assert!(
        ran.stderr.contains("becomes its primary address"),
        "{ran:#?}"
    );
    assert!(ran.stdout.contains("no certificate"), "{ran:#?}");
    assert!(
        ran.stdout.contains("primary address of `fresh`"),
        "{ran:#?}"
    );

    let ran = run(
        home.signed_in(&mock).args(["addresses", "list", "demo"]),
        "",
    )
    .expect(0);
    assert!(ran.stdout.contains("CERTIFICATE"), "{ran:#?}");
    assert!(ran.stdout.contains("no certificate"), "{ran:#?}");

    run(
        home.signed_in(&mock)
            .args(["addresses", "remove", "demo", "sales.apps.example.org"]),
        "",
    )
    .expect(0);

    // A name that cannot be a domain never reaches the server.
    let before = mock.requests().len();
    for bad in ["Sales.Example.org", "*.example.org", "localhost", "a..b"] {
        let ran = run(
            home.signed_in(&mock)
                .args(["addresses", "add", "fresh", "--domain", "--", bad]),
            "",
        );
        assert_eq!(ran.code, 2, "{bad}: {ran:#?}");
    }
    assert_eq!(mock.requests().len(), before);
}

#[test]
fn an_address_of_a_kind_this_client_does_not_know_is_listed_by_its_word() {
    let mock = Mock::start(|r| {
        if r.is("GET", "/api/v1/spaces/demo/addresses") {
            return Some(Reply::Json(
                200,
                serde_json::json!([
                    {"value": "demo", "kind": "generated", "primary": true,
                     "url": "https://demo.example-apps.com/"},
                    {"value": "demo.example.org", "kind": "tunnel", "primary": false,
                     "url": "https://demo.example.org/"}
                ]),
            ));
        }
        None
    });
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock).args(["addresses", "list", "demo"]),
        "",
    )
    .expect(0);
    let row = ran
        .stdout
        .lines()
        .find(|line| line.contains("demo.example.org"))
        .unwrap_or_else(|| panic!("{ran:#?}"));
    assert!(row.contains("tunnel"), "{ran:#?}");
    let json = run(
        home.signed_in(&mock)
            .args(["--json", "addresses", "list", "demo"]),
        "",
    )
    .expect(0);
    let listed: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
    assert_eq!(listed[1]["kind"], "tunnel");
}

// ---- values for one run (stage 3d) ----

fn queued_run() -> serde_json::Value {
    serde_json::json!({
        "id": openseat_types::id::RunId::new().to_string(), "space": "nightly",
        "version": 3, "trigger": "api", "retry_of": null, "attempt": 1,
        "requested_by": "ada", "state": "queued", "exit_code": null,
        "reason": null, "output_id": null,
        "created_at": "2026-11-30T10:00:00.000Z", "started_at": null,
        "finished_at": null,
        "params": { "day": "2026-11-28", "year": 2026 }, "variant": null
    })
}

#[test]
fn run_sends_each_param_as_text_and_without_params_no_body() {
    let mock = Mock::start(|r| {
        r.is("POST", "/api/v1/spaces/nightly/runs")
            .then(|| Some(Reply::Json(202, queued_run())))
            .flatten()
    });
    let home = Home::new();
    run(
        home.signed_in(&mock).args([
            "run",
            "nightly",
            "--param",
            "day=2026-11-28",
            "--param",
            "note=a=b --output-dir=/etc",
        ]),
        "",
    )
    .expect(0);
    run(home.signed_in(&mock).args(["run", "nightly"]), "").expect(0);
    let calls = mock.calls("POST", "/api/v1/spaces/nightly/runs");
    assert_eq!(calls.len(), 2);
    let sent: openseat_types::api::runs::CreateRun = calls[0].json();
    let params = sent.params.unwrap();
    // The first `=` separates the name; the value is text, as typed.
    assert_eq!(params["day"], "2026-11-28");
    assert_eq!(params["note"], "a=b --output-dir=/etc");
    assert_eq!(params.len(), 2);
    assert!(calls[1].body.is_empty(), "{:?}", calls[1]);
}

/// M2 of the review of 3d.1-B: a Hub older than parameters ignores the
/// values and starts a run with the defaults; the command fails and names
/// the run.
#[test]
fn values_a_hub_did_not_take_fail_the_command_and_name_the_run() {
    let mut older = queued_run();
    older.as_object_mut().unwrap().remove("params");
    older.as_object_mut().unwrap().remove("variant");
    let id = older["id"].as_str().unwrap().to_owned();
    let mock = Mock::start(move |r| {
        r.is("POST", "/api/v1/spaces/nightly/runs")
            .then(|| Some(Reply::Json(202, older.clone())))
            .flatten()
    });
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock)
            .args(["run", "nightly", "--param", "day=2026-11-28", "--follow"]),
        "",
    );
    assert_ne!(ran.code, 0, "{ran:#?}");
    assert!(ran.stderr.contains("older"), "{ran:#?}");
    assert!(ran.stderr.contains(&id), "{ran:#?}");
    assert!(ran.stderr.contains("defaults"), "{ran:#?}");
    assert!(!ran.all().contains("2026-11-28"), "{ran:#?}");
    // Nothing was followed.
    assert_eq!(mock.calls("POST", "/api/v1/spaces/nightly/runs").len(), 1);
    assert!(
        mock.calls("GET", &format!("/api/v1/runs/{id}/log"))
            .is_empty()
    );
    assert!(mock.calls("GET", &format!("/api/v1/runs/{id}")).is_empty());
    // Without values, the same answer is a run like any other.
    run(home.signed_in(&mock).args(["run", "nightly"]), "").expect(0);
}

#[test]
fn a_malformed_param_costs_no_request_and_is_not_repeated() {
    let mock = Mock::start(|_| None);
    let home = Home::new();
    for args in [
        ["run", "nightly", "--param", "hidden-value"],
        ["run", "nightly", "--param", "=hidden-value"],
    ] {
        let ran = run(home.signed_in(&mock).args(args), "").expect(2);
        assert!(!ran.all().contains("hidden-value"), "{ran:#?}");
    }
    let ran = run(
        home.signed_in(&mock).args([
            "run",
            "nightly",
            "--param",
            "day=one-hidden-value",
            "--param",
            "day=two",
        ]),
        "",
    )
    .expect(2);
    assert!(ran.stderr.contains("twice"), "{ran:#?}");
    assert!(!ran.all().contains("hidden-value"), "{ran:#?}");
    assert!(mock.requests().is_empty());
}

#[test]
fn params_lists_the_declarations_and_runs_show_their_values() {
    let mock = Mock::start(|r| {
        if r.is("GET", "/api/v1/spaces/sales/params") {
            return Some(Reply::Json(
                200,
                serde_json::json!({
                    "region": { "type": "string", "default": "EMEA",
                                "choices": ["EMEA", "APAC", "AMER"] },
                    "year": { "type": "integer", "default": 2026 },
                }),
            ));
        }
        if r.is("GET", "/api/v1/spaces/empty/params") {
            return Some(Reply::Json(200, serde_json::json!({})));
        }
        if r.method == "GET" && r.path.starts_with("/api/v1/runs/") {
            return Some(Reply::Json(200, queued_run()));
        }
        None
    });
    let home = Home::new();
    let ran = run(home.signed_in(&mock).args(["params", "sales"]), "").expect(0);
    let lines: Vec<&str> = ran.stdout.lines().collect();
    assert!(lines[0].starts_with("NAME"), "{ran:#?}");
    assert!(
        lines[1].contains("region") && lines[1].contains("EMEA, APAC, AMER"),
        "{ran:#?}"
    );
    assert!(
        lines[2].contains("year") && lines[2].contains("integer"),
        "{ran:#?}"
    );
    assert!(ran.stdout.contains("never pass a secret"), "{ran:#?}");
    let ran = run(home.signed_in(&mock).args(["params", "empty"]), "").expect(0);
    assert!(ran.stdout.contains("declares no parameters"), "{ran:#?}");
    let id = openseat_types::id::RunId::new().to_string();
    let ran = run(home.signed_in(&mock).args(["runs", "show", &id]), "").expect(0);
    assert!(ran.stdout.contains("param:     day=2026-11-28"), "{ran:#?}");
    assert!(ran.stdout.contains("param:     year=2026"), "{ran:#?}");
}

#[test]
fn runs_lists_a_trigger_of_a_newer_hub_as_unknown() {
    // W0b: a run that came in by a door this release does not know is
    // read and shown, not refused (C25).
    let mut newer = queued_run();
    newer["trigger"] = serde_json::json!("webhook");
    let known = queued_run();
    let mock = Mock::start(move |r| {
        (r.method == "GET" && r.path.starts_with("/api/v1/spaces/nightly/runs")).then(|| {
            Reply::Json(
                200,
                serde_json::json!({"items": [newer.clone(), known.clone()], "next": null}),
            )
        })
    });
    let home = Home::new();
    let ran = run(home.signed_in(&mock).args(["runs", "nightly"]), "").expect(0);
    let rows: Vec<&str> = ran.stdout.lines().collect();
    assert!(rows[0].contains("TRIGGER"), "{ran:#?}");
    assert!(
        rows[1].contains("unknown") && !rows[1].contains("webhook"),
        "{ran:#?}"
    );
    assert!(rows[2].contains("api"), "{ran:#?}");
    let ran = run(
        home.signed_in(&mock).args(["runs", "nightly", "--json"]),
        "",
    )
    .expect(0);
    assert!(ran.stdout.contains("\"unknown\""), "{ran:#?}");
}

// ---- variants (stage 3d) ----

#[test]
fn run_with_a_variant_sends_its_name_alone() {
    let mut answer = queued_run();
    answer["variant"] = serde_json::json!("apac");
    let mock = Mock::start(move |r| {
        if r.is("GET", "/api/v1/spaces/nightly/variants") {
            return Some(Reply::Json(200, serde_json::json!([])));
        }
        r.is("POST", "/api/v1/spaces/nightly/runs")
            .then(|| Some(Reply::Json(202, answer.clone())))
            .flatten()
    });
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock)
            .args(["run", "nightly", "--variant", "apac"]),
        "",
    )
    .expect(0);
    assert!(
        ran.stdout.contains("variant `apac` of `nightly`"),
        "{ran:#?}"
    );
    let calls = mock.calls("POST", "/api/v1/spaces/nightly/runs");
    assert_eq!(calls.len(), 1);
    let sent: serde_json::Value = calls[0].json();
    assert_eq!(sent, serde_json::json!({ "variant": "apac" }));

    // Values and a variant together are refused before anything is sent.
    let ran = run(
        home.signed_in(&mock)
            .args(["run", "nightly", "--variant", "apac", "--param", "a=b"]),
        "",
    )
    .expect(2);
    assert!(ran.stderr.contains("--variant"), "{ran:#?}");
    assert_eq!(mock.calls("POST", "/api/v1/spaces/nightly/runs").len(), 1);

    // A name that cannot be a variant's, or none, is refused before
    // anything is sent: an empty one would mean the default to the Hub.
    for name in ["", "APAC", "a--b", "apac-", "1a", "a/b"] {
        for args in [
            &["run", "nightly", "--variant", name][..],
            &["runs", "outputs", "nightly", "--variant", name][..],
            &["schedule", "-s", "nightly", "--variant", name][..],
            &["mail", "nightly", "--variant", name][..],
        ] {
            let ran = run(home.signed_in(&mock).args(args), "");
            assert_eq!(ran.code, 2, "{args:?}: {ran:#?}");
            assert!(
                ran.stderr.contains("not a variant name"),
                "{args:?}: {ran:#?}"
            );
        }
    }
    assert_eq!(mock.calls("POST", "/api/v1/spaces/nightly/runs").len(), 1);
    assert_eq!(
        mock.calls("GET", "/api/v1/spaces/nightly/variants").len(),
        1
    );
}

/// A Hub older than variants would render, publish and mail the default:
/// the command asks first whether it knows variants, and sends nothing
/// when it does not.
#[test]
fn a_run_of_a_variant_is_never_asked_of_a_hub_older_than_variants() {
    let mock = Mock::start(move |r| {
        if r.is("GET", "/api/v1/spaces/nightly/variants") {
            let body = ErrorBody::from(Error::new(
                ErrorCode::RequestNotFound,
                "The Hub has nothing at this address.",
            ));
            return Some(Reply::Json(404, serde_json::to_value(body).unwrap()));
        }
        r.is("POST", "/api/v1/spaces/nightly/runs")
            .then(|| Some(Reply::Json(202, queued_run())))
            .flatten()
    });
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock)
            .args(["run", "nightly", "--variant", "apac", "--wait"]),
        "",
    );
    assert_ne!(ran.code, 0, "{ran:#?}");
    assert!(ran.stderr.contains("does not know variants"), "{ran:#?}");
    assert!(mock.calls("POST", "/api/v1/spaces/nightly/runs").is_empty());
}

/// A Hub that lists variants but started a run of the default anyway:
/// the second check, of the answer, fails the command and names the run.
#[test]
fn a_variant_a_hub_did_not_take_fails_the_command_and_names_the_run() {
    let older = queued_run();
    let id = older["id"].as_str().unwrap().to_owned();
    let mock = Mock::start(move |r| {
        if r.is("GET", "/api/v1/spaces/nightly/variants") {
            return Some(Reply::Json(200, serde_json::json!([])));
        }
        r.is("POST", "/api/v1/spaces/nightly/runs")
            .then(|| Some(Reply::Json(202, older.clone())))
            .flatten()
    });
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock)
            .args(["run", "nightly", "--variant", "apac", "--follow"]),
        "",
    );
    assert_ne!(ran.code, 0, "{ran:#?}");
    assert!(ran.stderr.contains("older than variants"), "{ran:#?}");
    assert!(ran.stderr.contains(&id), "{ran:#?}");
    assert!(
        mock.calls("GET", &format!("/api/v1/runs/{id}/log"))
            .is_empty()
    );
}

#[test]
fn variants_lists_names_schedules_what_each_shows_and_addresses() {
    let run_id = openseat_types::id::RunId::new();
    let listed = serde_json::json!([
        { "name": "apac", "params": { "region": "APAC", "year": 2026 },
          "schedule": { "schedule": "0 6 * * 1", "timezone": "Asia/Singapore",
                        "state": "active" },
          "address": "https://sales.apps.example.com/.openseat/variants/apac/",
          "output": { "run_id": run_id.to_string(), "version": 14,
                      "published_at": "2026-11-30T22:00:04Z" } },
        { "name": "emea", "params": { "region": "EMEA", "year": 2026 },
          "schedule": null,
          "address": "https://sales.apps.example.com/.openseat/variants/emea/",
          "output": null },
    ]);
    let mock = Mock::start(move |r| {
        if r.is("GET", "/api/v1/spaces/sales/variants") {
            return Some(Reply::Json(200, listed.clone()));
        }
        if r.is("GET", "/api/v1/spaces/plain/variants") {
            return Some(Reply::Json(200, serde_json::json!([])));
        }
        None
    });
    let home = Home::new();
    let ran = run(home.signed_in(&mock).args(["variants", "sales"]), "").expect(0);
    let lines: Vec<&str> = ran.stdout.lines().collect();
    assert!(lines[0].starts_with("NAME"), "{ran:#?}");
    for header in ["SCHEDULE", "SHOWS", "ADDRESS"] {
        assert!(lines[0].contains(header), "{ran:#?}");
    }
    assert!(
        lines[1].starts_with("apac")
            && lines[1].contains("0 6 * * 1 (Asia/Singapore)")
            && lines[1].contains(&format!("version 14, run {run_id}"))
            && lines[1].contains("/.openseat/variants/apac/"),
        "{ran:#?}"
    );
    assert!(
        lines[2].starts_with("emea") && lines[2].contains("no output yet"),
        "{ran:#?}"
    );
    // Values only when asked for.
    assert!(!ran.stdout.contains("region="), "{ran:#?}");
    let ran = run(
        home.signed_in(&mock)
            .args(["variants", "sales", "--values"]),
        "",
    )
    .expect(0);
    assert!(ran.stdout.contains("apac: region=APAC"), "{ran:#?}");
    let json = run(
        home.signed_in(&mock).args(["--json", "variants", "sales"]),
        "",
    )
    .expect(0);
    let shown: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
    assert_eq!(shown[0]["output"]["version"], 14);
    let ran = run(home.signed_in(&mock).args(["variants", "plain"]), "").expect(0);
    assert!(ran.stdout.contains("has no variants"), "{ran:#?}");
}

#[test]
fn outputs_of_one_variant_are_asked_for_by_name_and_show_it() {
    let output = |variant: serde_json::Value| {
        serde_json::json!({
            "id": openseat_types::id::RunId::new().to_string(),
            "run_id": openseat_types::id::RunId::new().to_string(),
            "version": 3, "size": 2048, "file_count": 4, "index_file": "index.html",
            "current": true, "created_at": "2026-11-30T10:00:00.000Z", "variant": variant,
        })
    };
    let page = serde_json::json!({
        "items": [output(serde_json::json!("apac")), output(serde_json::Value::Null)],
        "next": null,
    });
    let mock = Mock::start(move |r| {
        r.is("GET", "/api/v1/spaces/sales/outputs")
            .then(|| Some(Reply::Json(200, page.clone())))
            .flatten()
    });
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock)
            .args(["runs", "outputs", "sales", "--variant", "apac"]),
        "",
    )
    .expect(0);
    let calls = mock.calls("GET", "/api/v1/spaces/sales/outputs");
    assert!(
        calls[0].query.contains("variant=apac"),
        "{:?}",
        calls[0].query
    );
    let lines: Vec<&str> = ran.stdout.lines().collect();
    assert!(lines[0].contains("VARIANT"), "{ran:#?}");
    assert!(lines[1].contains(" apac "), "{ran:#?}");
    assert!(lines[2].contains(" - "), "{ran:#?}");
    run(home.signed_in(&mock).args(["runs", "outputs", "sales"]), "").expect(0);
    let calls = mock.calls("GET", "/api/v1/spaces/sales/outputs");
    assert!(!calls[1].query.contains("variant"), "{:?}", calls[1].query);
}

#[test]
fn a_variants_schedule_and_mail_are_asked_for_by_name_and_never_from_an_older_hub() {
    let schedule = serde_json::json!({
        "schedule": "0 6 * * 1", "timezone": "Asia/Singapore", "missed": "skip",
        "state": "paused", "next": [], "last": null,
    });
    let mail = serde_json::json!({
        "on_success": [], "on_failure": [], "set_by": null, "revision": 0,
        "variant": "apac", "own": false,
    });
    let mock = Mock::start(move |r| {
        if r.is("GET", "/api/v1/spaces/sales/variants") {
            return Some(Reply::Json(200, serde_json::json!([])));
        }
        if r.is("GET", "/api/v1/spaces/old/variants") {
            let body = ErrorBody::from(Error::new(
                ErrorCode::RequestNotFound,
                "The Hub has nothing at this address.",
            ));
            return Some(Reply::Json(404, serde_json::to_value(body).unwrap()));
        }
        if r.is("POST", "/api/v1/spaces/sales/schedule/pause")
            || r.is("GET", "/api/v1/spaces/sales/schedule")
        {
            return Some(Reply::Json(200, schedule.clone()));
        }
        if r.is("GET", "/api/v1/spaces/sales/mail") {
            return Some(Reply::Json(200, mail.clone()));
        }
        if r.is("PUT", "/api/v1/spaces/sales/mail") {
            return Some(Reply::Json(
                200,
                serde_json::json!({
                    "on_success": ["apac@example.com"], "on_failure": [],
                    "set_by": "admin", "revision": 1, "variant": "apac", "own": true,
                }),
            ));
        }
        None
    });
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock)
            .args(["schedule", "-s", "sales", "--variant", "apac", "--pause"]),
        "",
    )
    .expect(0);
    assert!(ran.stdout.contains("variant:  apac"), "{ran:#?}");
    let calls = mock.calls("POST", "/api/v1/spaces/sales/schedule/pause");
    assert_eq!(calls[0].query, "variant=apac", "{calls:?}");
    // A variant's schedule is set in the project file only.
    run(
        home.signed_in(&mock)
            .args(["schedule", "0 6 * * 1", "-s", "sales", "--variant", "apac"]),
        "",
    )
    .expect(2);
    run(
        home.signed_in(&mock)
            .args(["schedule", "--clear", "-s", "sales", "--variant", "apac"]),
        "",
    )
    .expect(2);

    let ran = run(
        home.signed_in(&mock).args([
            "mail",
            "sales",
            "--variant",
            "apac",
            "--on-success",
            "apac@example.com",
        ]),
        "",
    )
    .expect(0);
    assert!(ran.stdout.contains("variant:    apac"), "{ran:#?}");
    let read = mock.calls("GET", "/api/v1/spaces/sales/mail");
    assert_eq!(read[0].query, "variant=apac", "{read:?}");
    let put = mock.calls("PUT", "/api/v1/spaces/sales/mail");
    assert_eq!(put[0].query, "variant=apac", "{put:?}");
    // The tag names the variant: a revision read for another is refused.
    assert_eq!(put[0].header("if-match"), Some("apac:0"), "{put:?}");
    // Its own lists only, and none for failures: it says so.
    assert!(ran.stdout.contains("settings of its own"), "{ran:#?}");
    assert!(
        ran.stdout.contains("failures are mailed to nobody"),
        "{ran:#?}"
    );
    let ran = run(
        home.signed_in(&mock)
            .args(["mail", "sales", "--variant", "apac"]),
        "",
    )
    .expect(0);
    assert!(
        ran.stdout
            .contains("failures go to the space's on-failure list"),
        "{ran:#?}"
    );

    // An older Hub would pause or change the default's instead: nothing
    // is sent to it but the question whether it knows variants.
    for args in [
        &["schedule", "-s", "old", "--variant", "apac", "--pause"][..],
        &["mail", "old", "--variant", "apac", "--on-failure", "owner"][..],
    ] {
        let ran = run(home.signed_in(&mock).args(args), "");
        assert_ne!(ran.code, 0, "{ran:#?}");
        assert!(ran.stderr.contains("does not know variants"), "{ran:#?}");
    }
    assert!(
        mock.calls("POST", "/api/v1/spaces/old/schedule/pause")
            .is_empty()
    );
    assert!(mock.calls("GET", "/api/v1/spaces/old/mail").is_empty());
    assert!(mock.calls("PUT", "/api/v1/spaces/old/mail").is_empty());
}

fn rebuild_of(
    state: openseat_types::api::rebuilds::RebuildState,
    spaces: &[(
        &str,
        openseat_types::api::rebuilds::RebuildSpaceState,
        Option<&str>,
    )],
) -> openseat_types::api::rebuilds::Rebuild {
    use openseat_types::api::rebuilds::{Rebuild, RebuildSpace};
    Rebuild {
        id: "0193a5b0-0000-7000-8000-0000000000a1".parse().unwrap(),
        state,
        requested_by: Some("admin".into()),
        to_backend: None,
        allow_weaker: false,
        include_owner_integrations: false,
        spaces: spaces
            .iter()
            .map(|(name, state, reason)| RebuildSpace {
                space: name.parse().unwrap(),
                state: *state,
                phase: None,
                deployment_id: None,
                reason: reason.map(str::to_owned),
            })
            .collect(),
        created_at: ts(),
        updated_at: ts(),
    }
}

#[test]
fn admin_rebuild_follows_the_rebuild_and_exits_1_when_a_space_failed() {
    use openseat_types::api::rebuilds::{RebuildRequest, RebuildSpaceState as S, RebuildState};
    let started = rebuild_of(
        RebuildState::Running,
        &[
            (
                "owned",
                S::Skipped,
                Some("an integration is attached as `owner`"),
            ),
            ("a", S::Deploying, None),
            ("b", S::Waiting, None),
        ],
    );
    let finished = rebuild_of(
        RebuildState::Finished,
        &[
            (
                "owned",
                S::Skipped,
                Some("an integration is attached as `owner`"),
            ),
            ("a", S::Succeeded, None),
            ("b", S::Failed, Some("the new version did not start")),
        ],
    );
    let path = format!("/api/v1/admin/rebuilds/{}", started.id);
    let reads = Arc::new(AtomicUsize::new(0));
    let mock = {
        let (started, finished, path, reads) = (
            started.clone(),
            finished.clone(),
            path.clone(),
            reads.clone(),
        );
        Mock::start(move |r| {
            if r.is("POST", "/api/v1/admin/rebuilds") {
                return json(202, &started);
            }
            if r.is("GET", &path) {
                let n = reads.fetch_add(1, Ordering::SeqCst);
                return json(200, if n == 0 { &started } else { &finished });
            }
            if r.is("POST", &format!("{path}/cancel")) {
                let mut cancelled = finished.clone();
                cancelled.state = RebuildState::Cancelled;
                return json(200, &cancelled);
            }
            None
        })
    };
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock)
            .args(["admin", "rebuild", "owned", "a", "b"]),
        "",
    )
    .expect(1);
    let sent: RebuildRequest = mock.calls("POST", "/api/v1/admin/rebuilds")[0].json();
    assert_eq!(
        sent,
        RebuildRequest {
            spaces: vec![
                "owned".parse().unwrap(),
                "a".parse().unwrap(),
                "b".parse().unwrap()
            ],
            ..RebuildRequest::default()
        }
    );
    for expected in [
        "skipped owned: an integration is attached as `owner`",
        "a: succeeded",
        "b: failed: the new version did not start",
    ] {
        assert!(ran.stdout.contains(expected), "{expected}: {ran:#?}");
    }
    assert!(
        ran.stderr.contains("1 succeeded, 1 failed, 1 skipped"),
        "{ran:#?}"
    );

    // `--all` and naming spaces exclude each other.
    run(
        home.signed_in(&mock)
            .args(["admin", "rebuild", "a", "--all"]),
        "",
    )
    .expect(2);

    // [4.1-E] A move: `--allow-weaker` only with `--to-backend`, and a
    // notice before anything stops.
    run(
        home.signed_in(&mock)
            .args(["admin", "rebuild", "a", "--allow-weaker"]),
        "",
    )
    .expect(2);
    let ran = run(
        home.signed_in(&mock).args([
            "admin",
            "rebuild",
            "a",
            "--to-backend",
            "gpu",
            "--allow-weaker",
        ]),
        "",
    );
    let sent: RebuildRequest = mock.calls("POST", "/api/v1/admin/rebuilds")[1].json();
    assert_eq!(
        sent,
        RebuildRequest {
            spaces: vec!["a".parse().unwrap()],
            to_backend: Some("gpu".into()),
            allow_weaker: true,
            ..RebuildRequest::default()
        }
    );
    let said = format!("{}{}", ran.stdout, ran.stderr);
    assert!(
        said.contains("notice: each space moves to the backend `gpu`") && said.contains("stops"),
        "{ran:#?}"
    );

    let ran = run(
        home.signed_in(&mock)
            .args(["admin", "rebuilds", &started.id.to_string(), "--cancel"]),
        "",
    )
    .expect(0);
    assert!(ran.stdout.contains("cancelled"), "{ran:#?}");
    assert_eq!(mock.calls("POST", &format!("{path}/cancel")).len(), 1);
}

/// [4.3-I] `openseat admin images` shows each image's current id and the
/// older ids versions still need, with their counts; `admin rebuild
/// --image` sends the name, alone.
#[test]
fn admin_images_lists_the_ids_and_rebuild_takes_an_image() {
    use openseat_types::api::images::{ImageIdInfo, ImageInfo, ImageState};
    use openseat_types::api::rebuilds::{RebuildRequest, RebuildSpaceState as S, RebuildState};
    let id = |c: char, versions: u64, spaces: u64| ImageIdInfo {
        id: c.to_string().repeat(64),
        state: ImageState::Usable,
        reason: None,
        examined: true,
        os: "debian".into(),
        os_version: "12".into(),
        arch: "x86_64".into(),
        versions,
        spaces,
        environments: 1,
    };
    let mut fresh = id('e', 0, 0);
    fresh.examined = false;
    fresh.state = ImageState::Unusable;
    fresh.reason = Some("not examined yet".into());
    fresh.os = "unknown".into();
    let images = vec![
        ImageInfo {
            name: "py".into(),
            reference: "localhost/py:1".into(),
            configured: true,
            current: Some(id('c', 2, 2)),
            older: vec![id('a', 3, 1)],
        },
        ImageInfo {
            name: "gone".into(),
            reference: "localhost/gone:1".into(),
            configured: true,
            current: None,
            older: Vec::new(),
        },
        ImageInfo {
            name: "fresh".into(),
            reference: "localhost/fresh:1".into(),
            configured: true,
            current: Some(fresh),
            older: Vec::new(),
        },
        ImageInfo {
            name: "retired".into(),
            reference: String::new(),
            configured: false,
            current: None,
            older: vec![id('b', 1, 0)],
        },
    ];
    let finished = rebuild_of(RebuildState::Finished, &[("old", S::Succeeded, None)]);
    let path = format!("/api/v1/admin/rebuilds/{}", finished.id);
    let mock = {
        let (images, finished) = (images.clone(), finished.clone());
        Mock::start(move |r| {
            if r.is("GET", "/api/v1/admin/images") {
                return json(200, &images);
            }
            if r.is("POST", "/api/v1/admin/rebuilds") {
                return json(202, &finished);
            }
            if r.is("GET", &path) {
                return json(200, &finished);
            }
            None
        })
    };
    let home = Home::new();
    let ran = run(home.signed_in(&mock).args(["admin", "images"]), "").expect(0);
    let lines: Vec<Vec<&str>> = ran
        .stdout
        .lines()
        .map(|l| l.split_whitespace().collect())
        .collect();
    assert!(
        lines.contains(&vec![
            "py",
            "current",
            "cccccccccccc",
            "usable",
            "debian",
            "12",
            "x86_64",
            "2",
            "2",
            "1"
        ]),
        "{ran:#?}"
    );
    assert!(
        lines.contains(&vec![
            "py",
            "older",
            "aaaaaaaaaaaa",
            "usable",
            "debian",
            "12",
            "x86_64",
            "1",
            "3",
            "1"
        ]),
        "{ran:#?}"
    );
    assert!(
        lines.contains(&vec![
            "retired",
            "older,",
            "not",
            "configured",
            "bbbbbbbbbbbb",
            "usable",
            "debian",
            "12",
            "x86_64",
            "0",
            "1",
            "1"
        ]),
        "{ran:#?}"
    );
    assert!(
        ran.stdout
            .lines()
            .any(|l| l.starts_with("fresh") && l.contains("not examined")),
        "{ran:#?}"
    );
    assert!(
        ran.stdout
            .contains("absent: the runtime has no image `localhost/gone:1`"),
        "{ran:#?}"
    );
    assert!(
        ran.stdout.contains("openseat admin rebuild --image"),
        "{ran:#?}"
    );
    let ran = run(
        home.signed_in(&mock).args(["admin", "images", "--json"]),
        "",
    )
    .expect(0);
    let read: Vec<ImageInfo> = serde_json::from_str(&ran.stdout).unwrap();
    assert_eq!(read, images);

    run(
        home.signed_in(&mock)
            .args(["admin", "rebuild", "--image", "py"]),
        "",
    )
    .expect(0);
    let sent: RebuildRequest = mock.calls("POST", "/api/v1/admin/rebuilds")[0].json();
    assert_eq!(
        sent,
        RebuildRequest {
            image: Some("py".into()),
            ..RebuildRequest::default()
        }
    );
    // An image does not go with spaces, `--all` or `--to-backend`.
    for args in [
        &["admin", "rebuild", "a", "--image", "py"][..],
        &["admin", "rebuild", "--all", "--image", "py"][..],
        &["admin", "rebuild", "--image", "py", "--to-backend", "b"][..],
        &["admin", "rebuild"][..],
    ] {
        run(home.signed_in(&mock).args(args), "").expect(2);
    }
    assert_eq!(mock.calls("POST", "/api/v1/admin/rebuilds").len(), 1);
}

fn backend_info(
    name: &str,
    state: openseat_types::api::backends::BackendState,
    default: bool,
) -> openseat_types::api::backends::BackendInfo {
    openseat_types::api::backends::BackendInfo {
        name: name.into(),
        kind: "systemd".into(),
        state,
        default,
        testing_only: false,
        unprotected: false,
        warning: None,
        protections: Vec::new(),
        established_at: None,
        spaces: 2,
        instances: 1,
        publishers: if default {
            Vec::new()
        } else {
            vec!["team".into()]
        },
        sweep: None,
        api_token: None,
        kubernetes: None,
        volumes: None,
        unknown: Vec::new(),
        unknown_why: Vec::new(),
    }
}

/// `openseat admin backends` lists the backends; `open`, `close` and
/// `stop` send the state, and a refusal is printed with its code.
#[test]
fn admin_backends_lists_and_changes_their_state() {
    use openseat_types::api::backends::{BackendState as S, SetBackendState};
    let mock = Mock::start(|r| {
        if r.is("GET", "/api/v1/admin/backends") {
            return json(
                200,
                &vec![
                    backend_info("main", S::Open, true),
                    backend_info("gpu", S::Closed, false),
                    backend_info("old", S::Missing, false),
                    openseat_types::api::backends::BackendInfo {
                        kind: "kubernetes".into(),
                        sweep: Some(openseat_types::api::backends::SweepInfo {
                            state: openseat_types::api::backends::SweepState::Shut,
                            why: Some("the database records no clean stop".into()),
                            unknown_pods: vec!["openseat-pod-a".into(), "openseat-pod-b".into()],
                            to_open: Some(
                                "stop the Hub, look at the pods with `openseat-hub backend \
                                 sweep k8s --list`"
                                    .into(),
                            ),
                        }),
                        ..backend_info("k8s", S::Open, false)
                    },
                ],
            );
        }
        if r.is("POST", "/api/v1/admin/backends/main/state") {
            return error(
                ErrorCode::BackendIsDefault,
                "`main` is the default backend and cannot be closed",
            );
        }
        if r.is("POST", "/api/v1/admin/backends/gpu/state") {
            let sent: SetBackendState = r.json();
            return json(200, &backend_info("gpu", sent.state, false));
        }
        None
    });
    let home = Home::new();
    let ran = run(home.signed_in(&mock).args(["admin", "backends"]), "").expect(0);
    for expected in ["main (default)", "closed", "missing", "team", "everyone"] {
        assert!(ran.stdout.contains(expected), "{expected}: {ran:#?}");
    }
    // Stage 6, C35: a sweep that is shut says so, why, which pods were
    // found without a row, and what to run; a backend without pods says
    // nothing of a sweep.
    for expected in [
        "k8s: sweep of pods without a row in the database: SHUT (none is deleted): the \
         database records no clean stop",
        "k8s: pods found without a row: 2: openseat-pod-a, openseat-pod-b",
        "k8s: to turn it on: stop the Hub, look at the pods with `openseat-hub backend sweep \
         k8s --list`",
    ] {
        assert!(ran.stdout.contains(expected), "{expected}: {ran:#?}");
    }
    assert!(!ran.stdout.contains("main: sweep"), "{ran:#?}");
    let ran = run(
        home.signed_in(&mock)
            .args(["admin", "backends", "stop", "gpu"]),
        "",
    )
    .expect(0);
    assert!(ran.stdout.contains("`gpu` is stopped"), "{ran:#?}");
    for (word, state) in [("open", S::Open), ("close", S::Closed)] {
        run(
            home.signed_in(&mock)
                .args(["admin", "backends", word, "gpu"]),
            "",
        )
        .expect(0);
        let sent: SetBackendState = mock
            .calls("POST", "/api/v1/admin/backends/gpu/state")
            .last()
            .unwrap()
            .json();
        assert_eq!(sent.state, state);
    }
    let ran = run(
        home.signed_in(&mock)
            .args(["admin", "backends", "close", "main"]),
        "",
    )
    .expect(1);
    assert!(ran.stderr.contains("backend.is_default"), "{ran:#?}");
}

/// [6.4-B] The token of a Hub outside the cluster (C83): `admin status`
/// and `admin backends` show its end with the thresholds of `check`, a
/// warning and a problem by their level; a backend without one says
/// nothing of a token.
#[test]
fn admin_status_and_backends_show_the_token_of_a_hub_outside() {
    use openseat_types::api::backends::{ApiTokenInfo, BackendState as S, TokenLevel, VolumesInfo};
    use openseat_types::api::galaxies::QuotaMethod;
    let with_volumes =
        |name: &str, quota, reason: Option<&str>| openseat_types::api::backends::BackendInfo {
            volumes: Some(VolumesInfo {
                quota,
                reason: reason.map(str::to_owned),
            }),
            ..backend_info(name, S::Open, false)
        };
    let k8s = |level, text: &str| openseat_types::api::backends::BackendInfo {
        kind: "kubernetes".into(),
        api_token: Some(ApiTokenInfo {
            level,
            ends_at: None,
            text: text.into(),
            context: None,
            server: None,
            credential: None,
        }),
        ..backend_info("k8s", S::Open, true)
    };
    let soon = "the token ends at 2027-01-15 08:00:00 UTC, in 72 h (3 days): below seven days";
    let ended = "the token could not be read: the token file is empty";
    let long = "the token ends at 2027-03-15 08:00:00 UTC, in 1440 h (60 days)";
    let by_kubeconfig = "the context `hub-outside`, the server `https://192.0.2.20:6443`, a client \
                         certificate: the client certificate ends at 2027-03-15 08:00:00 UTC";
    let backends = vec![
        k8s(TokenLevel::Warning, soon),
        openseat_types::api::backends::BackendInfo {
            name: "k8s-b".into(),
            ..k8s(TokenLevel::Problem, ended)
        },
        openseat_types::api::backends::BackendInfo {
            name: "k8s-c".into(),
            ..k8s(TokenLevel::Good, long)
        },
        // [6.4-I] A kubeconfig's credential, with its context and server.
        openseat_types::api::backends::BackendInfo {
            name: "k8s-d".into(),
            kind: "kubernetes".into(),
            api_token: Some(ApiTokenInfo {
                level: TokenLevel::Good,
                ends_at: None,
                text: by_kubeconfig.into(),
                context: Some("hub-outside".into()),
                server: Some("https://192.0.2.20:6443".into()),
                credential: Some("a client certificate".into()),
            }),
            ..backend_info("k8s-d", S::Open, false)
        },
        backend_info("main", S::Open, false),
        with_volumes("hard", Some(QuotaMethod::Hard), None),
        with_volumes("counted", Some(QuotaMethod::Measured), Some("no prjquota")),
        with_volumes("none", None, Some("set `isolation.volume_gids`")),
        openseat_types::api::backends::BackendInfo {
            unknown: vec!["volumes".into()],
            ..backend_info("unread", S::Open, false)
        },
    ];
    let listed = backends.clone();
    let status = serde_json::json!({
        "node": {"id": "local", "host": "hub", "platform": "linux"},
        "backend": {"name": "k8s", "kind": "kubernetes", "protections": [], "ready": true},
        "database": {"kind": "sqlite", "available": true, "schema_version": 1},
        "versions": {"hub": "0.1.0", "api": ["v1"], "project_schema": [1], "plan": 1,
            "uv": null, "renv": null},
        "host_budget": {"instances": 0, "max_instances": 10, "memory": "0B",
            "max_memory": null},
        "content_mode": "subdomain",
        "warnings": [],
        "backends": backends,
    });
    let mock = Mock::start(move |r| {
        if r.is("GET", "/api/v1/admin/status") {
            return json(200, &status);
        }
        if r.is("GET", "/api/v1/admin/backends") {
            return json(200, &listed);
        }
        None
    });
    let home = Home::new();
    let ran = run(home.signed_in(&mock).args(["admin", "status"]), "").expect(0);
    for expected in [
        format!("  API token: warning: {soon}"),
        format!("  API token: PROBLEM: {ended}"),
        format!("  API token: {long}"),
    ] {
        assert!(ran.stdout.contains(&expected), "{expected}: {ran:#?}");
    }
    assert_eq!(ran.stdout.matches("API token").count(), 3, "{ran:#?}");
    // How each backend keeps the quotas of volumes, where the Hub says it.
    for line in [
        "  volumes: quotas are enforced by the file system",
        "  volumes: quotas are NOT enforced, only measured: no prjquota",
        "  volumes: none can be made now: set `isolation.volume_gids`",
        "  volumes: UNKNOWN (what it can do for them was not read)",
    ] {
        assert!(ran.stdout.lines().any(|l| l == line), "{line}: {ran:#?}");
    }
    assert_eq!(ran.stdout.matches("volumes: ").count(), 4, "{ran:#?}");
    assert!(
        ran.stdout
            .contains(&format!("  API credential (kubeconfig): {by_kubeconfig}")),
        "{ran:#?}"
    );
    let ran = run(home.signed_in(&mock).args(["admin", "backends"]), "").expect(0);
    for expected in [
        format!("k8s: API token: warning: {soon}"),
        format!("k8s-b: API token: PROBLEM: {ended}"),
        format!("k8s-c: API token: {long}"),
    ] {
        assert!(ran.stdout.contains(&expected), "{expected}: {ran:#?}");
    }
    assert!(
        ran.stdout.contains(&format!(
            "k8s-d: API credential (kubeconfig): {by_kubeconfig}"
        )),
        "{ran:#?}"
    );
    assert!(!ran.stdout.contains("main: API token"), "{ran:#?}");
}

/// [4.1-C] `openseat status` shows the space's backend, and `openseat
/// versions` marks a version built on another backend than the space's.
#[test]
fn status_and_versions_show_the_backend() {
    let versions: Vec<Version> = [(2, "b"), (1, "a")]
        .into_iter()
        .map(|(number, backend)| Version {
            id: VersionId::new(),
            number,
            bundle_id: BundleId::new(),
            active: number == 2,
            interpreter_version: None,
            source: None,
            trigger: Default::default(),
            created_at: ts(),
            backend: Some(backend.into()),
            image: None,
            not_understood: None,
            program: None,
        })
        .collect();
    let mock = Mock::start(move |r| {
        if r.is("GET", "/api/v1/spaces/demo/versions") {
            return json(200, &Page::last(versions.clone()));
        }
        if r.is("GET", "/api/v1/spaces/demo") {
            let mut space = space(1, Some(2));
            space.backend = Some("b".into());
            return json(200, &space);
        }
        if r.is("GET", "/api/v1/spaces/demo/instances") {
            return json(200, &Page::<()>::last(Vec::new()));
        }
        None
    });
    let home = Home::new();
    let ran = run(home.signed_in(&mock).args(["versions", "-s", "demo"]), "").expect(0);
    let marked: Vec<&str> = ran.stdout.lines().filter(|l| l.contains(" *")).collect();
    assert_eq!(marked.len(), 1, "{ran:#?}");
    assert!(marked[0].trim_start().starts_with('1'), "{ran:#?}");
    assert!(
        ran.stdout
            .contains("built on another backend than the space's (b)"),
        "{ran:#?}"
    );
    let ran = run(home.signed_in(&mock).args(["status", "-s", "demo"]), "").expect(0);
    assert!(ran.stdout.contains("backend:  b"), "{ran:#?}");
}

/// `admin backends` says which parts of an entry the Hub did not read
/// (a read of the database that did not answer in time): they are shown as
/// not read, never as absent.
#[test]
fn admin_backends_says_what_it_did_not_read() {
    use openseat_types::api::backends::BackendState as S;
    let mut info = backend_info("main", S::Unknown, true);
    info.unknown = vec!["database".to_owned()];
    info.unknown_why = vec!["the database did not answer within 2 s".to_owned()];
    let mock = Mock::start(move |r| {
        if r.is("GET", "/api/v1/admin/backends") {
            return json(200, &vec![info.clone()]);
        }
        None
    });
    let home = Home::new();
    let ran = run(home.signed_in(&mock).args(["admin", "backends"]), "").expect(0);
    assert!(
        ran.stdout.contains("main: NOT READ (database)")
            && ran
                .stdout
                .contains("the database did not answer within 2 s")
            && ran.stdout.contains("may lack backends"),
        "{ran:#?}"
    );
}

/// [6.4-D] `admin status` while the gate of `hub.lock` is shut (C89,
/// C105): the parts the Hub did not read are said unknown, never as if
/// they were found absent, and the warnings say why.
#[test]
fn admin_status_says_what_it_did_not_read() {
    let status = serde_json::json!({
        "node": {"id": "local", "host": "hub", "platform": "linux"},
        "backend": {"name": "k8s", "kind": "kubernetes", "protections": [], "ready": true},
        "database": {"kind": "sqlite", "available": false, "schema_version": 1},
        "versions": {"hub": "0.1.0", "api": ["v1"], "project_schema": [1], "plan": 1,
            "uv": null, "renv": null},
        "host_budget": {"instances": 0, "max_instances": 10, "memory": "0B",
            "max_memory": null},
        "content_mode": "subdomain",
        "warnings": [
            "hub.lock: PROBLEM: hub.lock was last confirmed 25 s ago, more than 20 s",
            "status: the gate of hub.lock is shut, so the database is not read (the volume \
             does not answer); shown as unknown: database"
        ],
        "backends": [],
        "unknown": ["database", "backends"],
    });
    let mock = Mock::start(move |r| {
        if r.is("GET", "/api/v1/admin/status") {
            return json(200, &status);
        }
        None
    });
    let home = Home::new();
    let ran = run(home.signed_in(&mock).args(["admin", "status"]), "").expect(0);
    for expected in [
        "database: sqlite, UNKNOWN (not read), schema 1",
        "0 of 10 instances, 0B of unchecked memory",
        "backends: UNKNOWN (not read)",
        "warning:  hub.lock: PROBLEM: hub.lock was last confirmed 25 s ago",
        "warning:  status: the gate of hub.lock is shut, so the database is not read",
    ] {
        assert!(ran.stdout.contains(expected), "{expected}: {ran:#?}");
    }
    assert!(!ran.stdout.contains("NOT available"), "{ran:#?}");
}

// ----- openseat admin roles (AC5, task H4) -----

fn a_role(kind: &str, name: &str, perms: &[&str], revision: i64) -> serde_json::Value {
    let mut role = serde_json::json!({
        "kind": kind, "name": name, "key": name, "description": "",
        "permissions": perms, "locked": false, "seeded": false, "revision": revision,
        "holders": {"users": 1, "groups": 2, "rules": 3, "spaces": 2},
    });
    if kind == "server" {
        role["reach"] = "viewer".into();
    }
    role
}

/// A Hub with the six seeded roles and one custom space role, and the
/// catalogue's first lines.
fn roles_mock() -> Mock {
    let mut admin = a_role("server", "admin", &["*"], 1);
    admin["locked"] = true.into();
    admin["seeded"] = true.into();
    admin["reach"] = "*".into();
    admin["every_space"] = "owner".into();
    let mut owner = a_role("space", "owner", &["*"], 1);
    owner["locked"] = true.into();
    owner["seeded"] = true.into();
    let roles = [
        admin,
        a_role("server", "viewer", &[], 1),
        a_role("space", "collaborator", &["space.open", "space.deploy"], 2),
        a_role("space", "log-reader", &["space.logs.read", "space.open"], 3),
        owner,
        a_role("space", "viewer", &["space.open", "space.runs.read"], 1),
    ];
    let catalogue = serde_json::json!({"items": [
        {"name": "space.open", "kind": "space", "class": "read", "description": "Open the space."},
        {"name": "space.logs.read", "kind": "space", "class": "read", "description": "Read the logs."},
        {"name": "space.secrets.edit", "kind": "space", "class": "change", "description": "Change the secrets."},
        {"name": "server.status.read", "kind": "server", "class": "read", "description": "Read the status."},
    ], "next": null});
    Mock::start(move |r| {
        if r.is("GET", "/api/v1/permissions") {
            return json(200, &catalogue);
        }
        if r.is("GET", "/api/v1/roles") {
            let kind = r.query.strip_prefix("kind=");
            let items: Vec<_> = roles
                .iter()
                .filter(|role| kind.is_none_or(|k| role["kind"] == k))
                .collect();
            return json(200, &serde_json::json!({"items": items, "next": null}));
        }
        if let Some(rest) = r.path.strip_prefix("/api/v1/roles/") {
            let (kind, name) = rest.split_once('/').unwrap();
            let found = roles
                .iter()
                .find(|role| role["kind"] == kind && role["name"] == name);
            return match (r.method.as_str(), found) {
                ("GET", Some(role)) => json(200, role),
                ("PATCH", Some(role)) => {
                    let mut edited = role.clone();
                    edited["revision"] = (role["revision"].as_i64().unwrap() + 1).into();
                    json(200, &edited)
                }
                ("DELETE", Some(_)) => json(
                    200,
                    &serde_json::json!({"users": 1, "groups": 2, "rules": 3}),
                ),
                _ => error(ErrorCode::RequestNotFound, "no such role"),
            };
        }
        if r.is("POST", "/api/v1/roles") {
            let body: serde_json::Value = r.json();
            let mut made = a_role(
                body["kind"].as_str().unwrap(),
                body["name"].as_str().unwrap(),
                &[],
                1,
            );
            made["permissions"] = body["permissions"].clone();
            return json(201, &made);
        }
        None
    })
}

/// A catalogue this `openseat` cannot read stops `create` before the role is
/// made, not after.
#[test]
fn roles_create_reads_the_catalogue_before_it_makes_the_role() {
    let mock = Mock::start(|r| {
        if r.is("GET", "/api/v1/permissions") {
            return json(
                200,
                &serde_json::json!({"items": [{"name": 1}], "next": null}),
            );
        }
        if r.is("POST", "/api/v1/roles") {
            return json(201, &a_role("space", "deployer", &["space.open"], 1));
        }
        None
    });
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock).args([
            "admin",
            "roles",
            "create",
            "deployer",
            "--kind",
            "space",
            "--permission",
            "space.open",
        ]),
        "",
    );
    assert_ne!(ran.code, 0, "{ran:#?}");
    assert!(mock.calls("POST", "/api/v1/roles").is_empty(), "{ran:#?}");
}

/// A kind of a later release is listed with its word, and does not stop the
/// lists. What needs the kind says why it cannot go on.
#[test]
fn roles_of_a_kind_of_a_later_release_are_listed() {
    let mock = Mock::start(|r| {
        if r.is("GET", "/api/v1/permissions") {
            return json(
                200,
                &serde_json::json!({"items": [
                    {"name": "orbit.open", "kind": "orbit", "class": "read", "description": "Open."},
                    {"name": "space.open", "kind": "space", "class": "read", "description": "Open."},
                ], "next": null}),
            );
        }
        if r.is("GET", "/api/v1/roles") {
            let items = [
                a_role("space", "viewer", &["space.open"], 1),
                a_role("orbit", "pilot", &["orbit.open"], 1),
            ];
            return json(200, &serde_json::json!({"items": items, "next": null}));
        }
        None
    });
    let home = Home::new();
    let ran = run(home.signed_in(&mock).args(["admin", "roles", "list"]), "").expect(0);
    assert!(
        ran.stdout
            .lines()
            .any(|l| l.split_whitespace().take(2).eq(["pilot", "orbit"])),
        "{ran:#?}"
    );
    let ran = run(
        home.signed_in(&mock)
            .args(["admin", "roles", "permissions"]),
        "",
    )
    .expect(0);
    let at = |name: &str| ran.stdout.find(name).unwrap();
    assert!(at("space.open") < at("orbit.open"), "{ran:#?}");
    let ran = run(
        home.signed_in(&mock)
            .args(["admin", "roles", "show", "pilot"]),
        "",
    );
    assert_ne!(ran.code, 0, "{ran:#?}");
    assert!(ran.stderr.contains("the kind `orbit`"), "{ran:#?}");
}

#[test]
fn roles_list_prints_each_role_with_its_kind_count_and_holders() {
    let mock = roles_mock();
    let home = Home::new();
    let ran = run(home.signed_in(&mock).args(["admin", "roles", "list"]), "").expect(0);
    let line = |name: &str, kind: &str| {
        ran.stdout
            .lines()
            .find(|l| l.split_whitespace().take(2).eq([name, kind]))
            .unwrap_or_else(|| panic!("{name} {kind}: {ran:#?}"))
            .to_owned()
    };
    assert!(
        ran.stdout.lines().next().unwrap().contains("HOLDERS"),
        "{ran:#?}"
    );
    assert!(line("admin", "server").contains(" all "), "{ran:#?}");
    assert!(line("log-reader", "space").contains(" 2 "), "{ran:#?}");
    assert!(
        line("log-reader", "space").contains("1 account, 2 groups, 3 rules"),
        "{ran:#?}"
    );
    let ran = run(
        home.signed_in(&mock)
            .args(["admin", "roles", "list", "--kind", "server"]),
        "",
    )
    .expect(0);
    assert!(!ran.stdout.contains("log-reader"), "{ran:#?}");
    assert_eq!(
        mock.calls("GET", "/api/v1/roles").last().unwrap().query,
        "kind=server"
    );
}

#[test]
fn a_name_of_both_kinds_needs_the_kind() {
    let mock = roles_mock();
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock)
            .args(["admin", "roles", "show", "viewer"]),
        "",
    )
    .expect(2);
    assert!(
        ran.all().contains(
            "`viewer` is a server role and a space role. Say which with `--kind server` or `--kind space`."
        ),
        "{ran:#?}"
    );
    assert!(
        mock.requests().iter().all(|r| r.method == "GET"),
        "nothing is sent"
    );
    let ran = run(
        home.signed_in(&mock)
            .args(["admin", "roles", "show", "viewer", "--kind", "space"]),
        "",
    )
    .expect(0);
    assert!(ran.stdout.contains("space.runs.read"), "{ran:#?}");
    // A name of one kind needs no `--kind`; its permissions show with their descriptions.
    let ran = run(
        home.signed_in(&mock)
            .args(["admin", "roles", "show", "log-reader"]),
        "",
    )
    .expect(0);
    assert!(ran.stdout.contains("space.logs.read"), "{ran:#?}");
    assert!(ran.stdout.contains("Read the logs."), "{ran:#?}");
    assert!(ran.stdout.contains("2 groups"), "{ran:#?}");
}

#[test]
fn roles_create_from_another_role_starts_from_its_set() {
    let mock = roles_mock();
    let home = Home::new();
    run(
        home.signed_in(&mock).args([
            "admin",
            "roles",
            "create",
            "deployer",
            "--kind",
            "space",
            "--from",
            "collaborator",
            "--permission",
            "space.logs.read",
            "--description",
            "Deploys.",
        ]),
        "",
    )
    .expect(0);
    let sent = mock.calls("POST", "/api/v1/roles");
    let body: openseat_types::api::roles::CreateRole = sent[0].json();
    assert_eq!(body.name, "deployer");
    assert_eq!(body.description, "Deploys.");
    assert_eq!(
        body.permissions,
        ["space.deploy", "space.logs.read", "space.open"]
    );
    assert_eq!(body.reach, None);
    // A server role takes a reach and an every-space role.
    run(
        home.signed_in(&mock).args([
            "admin",
            "roles",
            "create",
            "auditor",
            "--kind",
            "server",
            "--reach",
            "viewer",
            "--every-space",
            "viewer",
            "--permission",
            "server.status.read",
        ]),
        "",
    )
    .expect(0);
    let body: openseat_types::api::roles::CreateRole =
        mock.calls("POST", "/api/v1/roles")[1].json();
    assert_eq!(body.reach.as_deref(), Some("viewer"));
    assert_eq!(body.every_space.as_deref(), Some("viewer"));
    // The role to copy must be of the same kind: the kind decides which is read.
    let ran = run(
        home.signed_in(&mock).args([
            "admin", "roles", "create", "copy", "--kind", "space", "--from", "admin",
        ]),
        "",
    );
    assert_ne!(ran.code, 0, "{ran:#?}");
}

#[test]
fn roles_edit_shows_the_change_asks_and_sends_the_revision_read() {
    let mock = roles_mock();
    let home = Home::new();
    let args = [
        "admin",
        "roles",
        "edit",
        "log-reader",
        "--add",
        "space.secrets.edit",
        "--remove",
        "space.logs.read",
    ];
    let ran = run(home.signed_in(&mock).args(args), "n\n").expect(2);
    assert!(ran.all().contains("space.secrets.edit"), "{ran:#?}");
    assert!(ran.all().contains("Change the secrets."), "{ran:#?}");
    assert!(ran.all().contains("space.logs.read"), "{ran:#?}");
    assert!(ran.all().contains("2 groups"), "{ran:#?}");
    assert!(ran.all().contains("Change the role? [y/N]"), "{ran:#?}");
    assert!(
        mock.calls("PATCH", "/api/v1/roles/space/log-reader")
            .is_empty()
    );
    run(home.signed_in(&mock).args(args), "y\n").expect(0);
    let sent = &mock.calls("PATCH", "/api/v1/roles/space/log-reader")[0];
    assert_eq!(sent.header("if-match"), Some("3"));
    let body: openseat_types::api::roles::UpdateRole = sent.json();
    assert_eq!(
        body.permissions.unwrap(),
        ["space.open", "space.secrets.edit"]
    );
    assert_eq!(body.name, None);
    // A rename and the every-space role cleared, without asking.
    let ran = run(
        home.signed_in(&mock).args([
            "admin",
            "roles",
            "edit",
            "log-reader",
            "--rename",
            "log-auditor",
            "-y",
        ]),
        "",
    )
    .expect(0);
    assert!(
        ran.stdout.contains("log-auditor") || ran.stdout.contains("log-reader"),
        "{ran:#?}"
    );
    let body: openseat_types::api::roles::UpdateRole =
        mock.calls("PATCH", "/api/v1/roles/space/log-reader")[1].json();
    assert_eq!(body.name.as_deref(), Some("log-auditor"));
    assert_eq!(body.permissions, None);
    // Nothing to change is a mistake of the command.
    run(
        home.signed_in(&mock)
            .args(["admin", "roles", "edit", "log-reader", "-y"]),
        "",
    )
    .expect(2);
    // A locked role is not edited, and nothing is sent.
    let ran = run(
        home.signed_in(&mock).args([
            "admin",
            "roles",
            "edit",
            "admin",
            "--add",
            "server.status.read",
            "-y",
        ]),
        "",
    )
    .expect(2);
    assert!(ran.all().contains("cannot be changed"), "{ran:#?}");
    assert_eq!(mock.calls("PATCH", "/api/v1/roles/server/admin").len(), 0);
}

#[test]
fn roles_delete_lists_the_holders_and_asks_first() {
    let mock = roles_mock();
    let home = Home::new();
    let args = [
        "admin",
        "roles",
        "delete",
        "log-reader",
        "--replace-with",
        "viewer",
    ];
    let ran = run(home.signed_in(&mock).args(args), "n\n").expect(2);
    assert!(
        ran.all().contains("1 account, 2 groups, 3 rules"),
        "{ran:#?}"
    );
    assert!(ran.all().contains("`viewer`"), "{ran:#?}");
    assert!(
        mock.calls("DELETE", "/api/v1/roles/space/log-reader")
            .is_empty()
    );
    let ran = run(home.signed_in(&mock).args(args).arg("-y"), "").expect(0);
    let sent = &mock.calls("DELETE", "/api/v1/roles/space/log-reader")[0];
    assert_eq!(sent.query, "replace_with=viewer");
    assert!(
        ran.stdout
            .contains("Moved 1 account, 2 groups and 3 rules to `viewer`"),
        "{ran:#?}"
    );
    // `--json` prints what the API answered.
    let ran = run(
        home.signed_in(&mock)
            .args(["admin", "roles", "delete", "log-reader", "-y", "--json"]),
        "",
    )
    .expect(0);
    let moved: openseat_types::api::roles::Moved = ran.parse();
    assert_eq!(moved.rules, 3);
    assert_eq!(
        mock.calls("DELETE", "/api/v1/roles/space/log-reader")[1].query,
        ""
    );
}

#[test]
fn roles_permissions_prints_the_catalogue_by_kind() {
    let mock = roles_mock();
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock)
            .args(["admin", "roles", "permissions"]),
        "",
    )
    .expect(0);
    let server = ran.stdout.find("server.status.read").expect("server");
    let space = ran.stdout.find("space.logs.read").expect("space");
    assert!(server < space, "servers first: {ran:#?}");
    assert!(ran.stdout.contains("change"), "{ran:#?}");
    assert!(ran.stdout.contains("Change the secrets."), "{ran:#?}");
}

#[test]
fn groups_role_sends_the_group_as_read_with_the_role_and_the_revision() {
    let mock = Mock::start(|r| {
        let group = |role: Option<&str>| {
            let mut group = serde_json::json!({
                "id": "0193a5b0-0000-7000-8000-000000000002", "name": "support",
                "members": ["alice"], "revision": 4,
                "created_at": "2026-11-29T12:00:00.000Z",
                "updated_at": "2026-11-29T12:00:00.000Z"
            });
            if let Some(role) = role {
                group["role"] = role.into();
            }
            group
        };
        if r.is("GET", "/api/v1/groups/support") {
            return json(200, &group(None));
        }
        if r.is("PUT", "/api/v1/groups/support") {
            let body: serde_json::Value = r.json();
            return json(200, &group(body["role"].as_str()));
        }
        None
    });
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock)
            .args(["admin", "groups", "role", "support", "log-watcher"]),
        "",
    )
    .expect(0);
    assert!(ran.stdout.contains("log-watcher"), "{ran:#?}");
    let sent = &mock.calls("PUT", "/api/v1/groups/support")[0];
    assert_eq!(sent.header("if-match"), Some("4"));
    let body: openseat_types::api::groups::GroupBody = sent.json();
    assert_eq!(body.role, Some(Some("log-watcher".to_owned())));
    assert_eq!(body.members, ["alice"]);
    // `--none` sends `null`, which takes the role away.
    run(
        home.signed_in(&mock)
            .args(["admin", "groups", "role", "support", "--none"]),
        "",
    )
    .expect(0);
    let body: serde_json::Value = mock.calls("PUT", "/api/v1/groups/support")[1].json();
    assert!(
        body["role"].is_null() && body.get("role").is_some(),
        "{body}"
    );
    // Neither a role nor `--none` is a mistake of the command.
    run(
        home.signed_in(&mock)
            .args(["admin", "groups", "role", "support"]),
        "",
    )
    .expect(2);
}

// ---- admin integrations create --discover ----

fn discovered_answer() -> serde_json::Value {
    serde_json::json!({
        "issuer": "https://id.example.com/realms/x",
        "authorize_url": "https://id.example.com/a",
        "token_url": "https://tokens.example.com/t",
        "userinfo_url": "https://id.example.com/u",
        "account_id_field": "sub",
        "scopes_supported": ["openid"],
        "client_credentials": false,
    })
}

fn integration_answer() -> serde_json::Value {
    serde_json::json!({
        "name": "corp", "display_name": "corp", "template": "oauth2", "kind": "user",
        "client_id": "cid", "scopes": [],
        "redirect_uri": "https://hub.example.com/auth/integrations/corp/callback",
        "created_at": "2026-12-22T12:00:00Z",
    })
}

fn discover_mock() -> Mock {
    Mock::start(|r| {
        if r.is("GET", "/api/v1/integration-discovery") {
            return json(200, &discovered_answer());
        }
        if r.is("POST", "/api/v1/integrations") {
            return json(201, &integration_answer());
        }
        None
    })
}

fn discover_args(secret: &Path) -> Vec<&std::ffi::OsStr> {
    let mut args: Vec<&std::ffi::OsStr> = [
        "admin",
        "integrations",
        "create",
        "corp",
        "--template",
        "oauth2",
        "--client-id",
        "cid",
        "--discover",
        "https://id.example.com/realms/x",
        "--client-secret-file",
    ]
    .iter()
    .map(|a| std::ffi::OsStr::new(*a))
    .collect();
    args.push(secret.as_os_str());
    args
}

#[test]
fn discover_reads_the_secret_file_before_asking_the_hub_anything() {
    let mock = discover_mock();
    let home = Home::new();
    let missing = home.path().join("no-such-secret");
    let ran = run(home.signed_in(&mock).args(discover_args(&missing)), "").expect(2);
    assert!(ran.stderr.contains("cannot read"), "{ran:#?}");
    assert!(mock.requests().is_empty(), "{:?}", mock.requests());
}

#[test]
fn discover_shows_what_was_found_and_creates_nothing_without_yes_when_not_asked_on_a_terminal() {
    let mock = discover_mock();
    let home = Home::new();
    let secret = home.path().join("secret");
    fs::write(&secret, "the-secret\n").unwrap();
    // Standard input here is a pipe, not a terminal: nobody can be asked.
    let ran = run(home.signed_in(&mock).args(discover_args(&secret)), "y\n").expect(2);
    for shown in [
        "https://id.example.com/a",
        "https://tokens.example.com/t",
        "Warning: the token address is on another host than the issuer's",
        "run the command again with --yes",
    ] {
        assert!(ran.stderr.contains(shown), "{shown}: {ran:#?}");
    }
    assert!(
        !ran.stderr.contains("the-secret") && !ran.stdout.contains("the-secret"),
        "{ran:#?}"
    );
    assert!(mock.calls("POST", "/api/v1/integrations").is_empty());
    assert_eq!(mock.calls("GET", "/api/v1/integration-discovery").len(), 1);
}

#[test]
fn discover_with_yes_creates_with_the_addresses_found_and_the_flags_win() {
    let mock = discover_mock();
    let home = Home::new();
    let secret = home.path().join("secret");
    fs::write(&secret, "the-secret\n").unwrap();
    let mut args = discover_args(&secret);
    args.extend(
        ["--yes", "--token-url", "https://own.example.com/t"]
            .iter()
            .map(|a| std::ffi::OsStr::new(*a)),
    );
    run(home.signed_in(&mock).args(args), "").expect(0);
    let sent = mock.calls("POST", "/api/v1/integrations");
    assert_eq!(sent.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert_eq!(body["authorize_url"], "https://id.example.com/a");
    assert_eq!(body["token_url"], "https://own.example.com/t");
    assert_eq!(body["userinfo_url"], "https://id.example.com/u");
    assert_eq!(body["account_id_field"], "sub");
    assert_eq!(body["client_secret"], "the-secret");
}

// ----- token scopes (AC6, task J8) -----

/// A token as the Hub lists it: `words` in `scopes`, and `entries` where
/// the Hub sends them.
fn a_listed_token(label: &str, words: &[&str], entries: &[&str]) -> serde_json::Value {
    let mut token = serde_json::json!({
        "id": "0193e9a2-0000-7000-8000-000000000001", "user": "pub-owner", "label": label,
        "scopes": words, "expires_at": "2027-01-22T10:00:00.000Z",
        "last_used_at": null, "created_at": "2026-12-23T10:00:00.000Z",
    });
    if !entries.is_empty() {
        token["entries"] = entries.to_vec().into();
    }
    token
}

#[test]
fn tokens_create_sends_entries_as_written() {
    let mock = Mock::start(|r| {
        r.is("POST", "/api/v1/tokens").then(|| {
            let mut made = a_listed_token("ci", &[], &["space.deploy:sales"]);
            made["value"] = "ost_new_value".into();
            Reply::Json(201, made)
        })
    });
    let home = Home::new();
    let entries = [
        "space.logs.read:sales",
        "space-role:log-reader:sales",
        "server.users.read",
    ];
    for args in [&["tokens"][..], &["admin", "tokens"][..]] {
        let mut command = home.signed_in(&mock);
        command.args(args).args(["create", "--label", "ci"]);
        for entry in entries {
            command.args(["--scope", entry]);
        }
        run(&mut command, "").expect(0);
        let sent = mock.calls("POST", "/api/v1/tokens");
        let body: openseat_types::api::tokens::CreateToken = sent.last().unwrap().json();
        assert_eq!(body.scopes, entries);
    }
    let sent = mock.calls("POST", "/api/v1/tokens").len();
    for bad in ["root", "space.nope", "space.open:Not A Name"] {
        let ran = run(
            home.signed_in(&mock)
                .args(["tokens", "create", "--label", "ci", "--scope", bad]),
            "",
        )
        .expect(2);
        assert!(ran.stderr.contains(bad), "{ran:#?}");
    }
    assert_eq!(mock.calls("POST", "/api/v1/tokens").len(), sent);
}

#[test]
fn tokens_show_prints_what_each_entry_gives() {
    let mut shown = a_listed_token(
        "ci",
        &[],
        &[
            "space-role:log-reader:sales",
            "server.users.read",
            "space.deploy",
            "space-role:0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a6f:sales",
        ],
    );
    shown["gives"] = serde_json::json!([
        {"entry": "space-role:log-reader:sales",
         "permissions": ["space.deployments.read", "space.logs.read", "space.open"],
         "held": ["space.deployments.read", "space.logs.read", "space.open"],
         "spaces": ["sales"], "spaces_more": 0},
        {"entry": "server.users.read", "permissions": ["server.users.read"],
         "held": [], "spaces": [], "spaces_more": 0},
        {"entry": "space.deploy", "permissions": ["space.deploy", "space.open"],
         "held": ["space.open"], "spaces": ["alpha", "other"], "spaces_more": 3},
        {"entry": "space-role:0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a6f:sales",
         "role_deleted": true, "permissions": [], "held": [], "spaces": [], "spaces_more": 0},
        {"entry": "admin", "permissions": ["*"], "held": [], "spaces": [], "spaces_more": 0},
        {"entry": "space.open", "permissions": ["space.open"],
         "held": ["space.open"], "spaces": [], "spaces_more": 2},
    ]);
    let answer = shown.clone();
    let mock = Mock::start(move |r| {
        r.is("GET", "/api/v1/tokens/0193e9a2-0000-7000-8000-000000000001")
            .then(|| Reply::Json(200, answer.clone()))
    });
    let home = Home::new();
    for args in [&["tokens"][..], &["admin", "tokens"][..]] {
        let ran = run(
            home.signed_in(&mock)
                .args(args)
                .args(["show", "0193e9a2-0000-7000-8000-000000000001"]),
            "",
        )
        .expect(0);
        let expected = "\
scope:
  space-role:log-reader:sales
    gives:  space.deployments.read, space.logs.read, space.open
    spaces: sales
  server.users.read
    gives:  nothing now: the account does not hold server.users.read
  space.deploy
    gives:  space.open
    not held: space.deploy
    spaces: alpha, other and 3 more
  space-role:0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a6f:sales
    gives:  nothing: the role was deleted
  admin
    gives:  nothing
  space.open
    gives:  space.open
    spaces: 2 that this credential may not open
";
        assert!(ran.stdout.ends_with(expected), "{ran:#?}");
        assert!(ran.stdout.contains("user:     pub-owner\n"), "{ran:#?}");
    }
    let ran = run(
        home.signed_in(&mock).args([
            "tokens",
            "show",
            "0193e9a2-0000-7000-8000-000000000001",
            "--json",
        ]),
        "",
    )
    .expect(0);
    let value: serde_json::Value = ran.parse();
    assert_eq!(value["gives"][1]["held"], serde_json::json!([]));
    assert_eq!(value["gives"][3]["role_deleted"], true);
}

#[test]
fn tokens_list_shows_entries_and_the_words_of_an_older_hub() {
    let mock = Mock::start(|r| {
        r.is("GET", "/api/v1/tokens").then(|| {
            Reply::Json(
                200,
                serde_json::json!({"items": [
                    a_listed_token("new", &["read"], &["read", "space.logs.read:sales"]),
                    a_listed_token("old", &["read", "deploy:sales"], &[]),
                ], "next": null}),
            )
        })
    });
    let home = Home::new();
    let ran = run(home.signed_in(&mock).args(["tokens", "list"]), "").expect(0);
    assert!(
        ran.stdout.contains("read,space.logs.read:sales"),
        "{ran:#?}"
    );
    assert!(ran.stdout.contains("read,deploy:sales"), "{ran:#?}");
}

/// A Hub with one custom space role that two tokens follow. The list of the
/// roles has the count alone, as the Hub answers it.
fn followed_role_mock() -> Mock {
    followed_role_mock_for(true, true)
}

/// As [`followed_role_mock`], for a credential that sees the counts of who
/// holds the role, the list of its tokens, both or neither.
fn followed_role_mock_for(sees_holders: bool, sees_followers: bool) -> Mock {
    let mut role = a_role("space", "log-reader", &["space.logs.read", "space.open"], 3);
    role["holders"]["tokens"] = 2.into();
    if !sees_holders {
        role.as_object_mut().unwrap().remove("holders");
    }
    let catalogue = serde_json::json!({"items": [
        {"name": "space.open", "kind": "space", "class": "read", "description": "Open the space."},
        {"name": "space.logs.read", "kind": "space", "class": "read", "description": "Read the logs."},
    ], "next": null});
    let followers = serde_json::json!([
        {"id": "0193e9a2-0000-7000-8000-000000000001", "user": "pub-owner", "label": "ci"},
        {"id": "0193e9a2-0000-7000-8000-000000000002", "user": "vwr", "label": "a\u{1b}b"},
    ]);
    Mock::start(move |r| {
        if r.is("GET", "/api/v1/permissions") {
            return json(200, &catalogue);
        }
        if r.is("GET", "/api/v1/roles") {
            return json(200, &serde_json::json!({"items": [role], "next": null}));
        }
        if r.path != "/api/v1/roles/space/log-reader" {
            return None;
        }
        match r.method.as_str() {
            "GET" => {
                let mut one = role.clone();
                if sees_followers {
                    one["followers"] = followers.clone();
                }
                json(200, &one)
            }
            "PATCH" => json(200, &role),
            "DELETE" => json(
                200,
                &serde_json::json!({"users": 1, "groups": 2, "rules": 3,
                    "revoked": followers, "revoked_count": 2}),
            ),
            _ => None,
        }
    })
}

const FOLLOWERS: &str = "\
\x20 0193e9a2-0000-7000-8000-000000000001  pub-owner  ci
  0193e9a2-0000-7000-8000-000000000002  vwr  a b
";

#[test]
fn a_role_is_warned_of_also_where_the_holders_are_not_seen() {
    let cases = [
        (
            "delete",
            true,
            format!("2 tokens are scoped to this role and will be revoked:\n{FOLLOWERS}"),
        ),
        (
            "delete",
            false,
            "Tokens that name this role will be revoked; this credential cannot see how \
             many.\n"
                .to_owned(),
        ),
        (
            "edit",
            false,
            "Tokens that name this role change with it; this credential cannot see how \
             many.\n"
                .to_owned(),
        ),
    ];
    for (act, sees_followers, said) in cases {
        let mock = followed_role_mock_for(false, sees_followers);
        let home = Home::new();
        let mut args = vec!["admin", "roles", act, "log-reader"];
        if act == "edit" {
            args.extend(["--remove", "space.logs.read"]);
        }
        let ran = run(home.signed_in(&mock).args(args), "n\n").expect(2);
        assert!(ran.stderr.starts_with(&said), "{act}: {ran:#?}");
    }
}

#[test]
fn roles_show_lists_the_tokens_that_follow() {
    let mock = followed_role_mock();
    let home = Home::new();
    let ran = run(
        home.signed_in(&mock)
            .args(["admin", "roles", "show", "log-reader"]),
        "",
    )
    .expect(0);
    assert!(
        ran.stdout.contains("3 rules in 2 spaces, 2 tokens"),
        "{ran:#?}"
    );
    assert!(
        ran.stdout.contains(&format!("tokens:\n{FOLLOWERS}")),
        "{ran:#?}"
    );
}

#[test]
fn a_role_is_not_edited_before_its_tokens_are_shown() {
    let mock = followed_role_mock();
    let home = Home::new();
    let edit = [
        "admin",
        "roles",
        "edit",
        "log-reader",
        "--remove",
        "space.logs.read",
    ];
    let ran = run(home.signed_in(&mock).args(edit), "n\n").expect(2);
    let said = format!("2 tokens follow this role and change with it.\n{FOLLOWERS}");
    assert!(ran.stderr.starts_with(&said), "{ran:#?}");
    assert!(
        mock.calls("PATCH", "/api/v1/roles/space/log-reader")
            .is_empty()
    );
}

#[test]
fn a_role_is_not_deleted_before_its_tokens_are_shown() {
    let mock = followed_role_mock();
    let home = Home::new();
    let delete = ["admin", "roles", "delete", "log-reader"];
    let said = format!("2 tokens are scoped to this role and will be revoked:\n{FOLLOWERS}");
    let ran = run(home.signed_in(&mock).args(delete), "n\n").expect(2);
    assert!(ran.stderr.starts_with(&said), "{ran:#?}");
    assert!(ran.stderr.contains("Delete the role?"), "{ran:#?}");
    assert!(
        mock.calls("DELETE", "/api/v1/roles/space/log-reader")
            .is_empty()
    );
    let ran = run(home.signed_in(&mock).args(delete).arg("--yes"), "").expect(0);
    assert!(ran.stderr.starts_with(&said), "{ran:#?}");
    assert!(ran.stdout.contains("Revoked 2 tokens."), "{ran:#?}");
    assert_eq!(
        mock.calls("DELETE", "/api/v1/roles/space/log-reader").len(),
        1
    );
}

#[test]
fn a_galaxys_space_is_listed_with_its_galaxy() {
    // The space as a Hub sends it that knows galaxies, and as one sends it
    // that knows a kind of owner this command line does not.
    let answer = |name: &str, owner: &str, kind: &str, galaxy: Option<&str>| {
        let mut shown = space(1, Some(4));
        shown.name = name.parse().unwrap();
        let mut value = serde_json::to_value(shown).unwrap();
        value["owner"] = owner.into();
        value["owner_kind"] = kind.into();
        if let Some(galaxy) = galaxy {
            value["galaxy"] = galaxy.into();
        }
        value
    };
    let ingest = answer("ingest", "galaxy:analytics", "galaxy", Some("analytics"));
    let ops = answer("ops", "steward:night-shift", "steward", None);
    let mock = Mock::start(move |r| {
        if r.is("GET", "/api/v1/spaces") {
            let items = [&ingest, &ops];
            return Some(Reply::Json(
                200,
                serde_json::json!({"items": items, "next": null}),
            ));
        }
        for (path, shown) in [("ingest", &ingest), ("ops", &ops)] {
            if r.is("GET", &format!("/api/v1/spaces/{path}")) {
                return Some(Reply::Json(200, shown.clone()));
            }
            if r.is("GET", &format!("/api/v1/spaces/{path}/instances")) {
                let none = serde_json::json!({"items": [], "next": null});
                return Some(Reply::Json(200, none));
            }
        }
        None
    });
    let home = Home::new();
    let status = |args: &[&str]| run(home.signed_in(&mock).arg("status").args(args), "").expect(0);

    let list = status(&["--all"]);
    let line = |name: &str| {
        let found = list.stdout.lines().find(|l| l.starts_with(name));
        let words: Vec<_> = found.unwrap().split_whitespace().collect();
        words.join(" ")
    };
    assert_eq!(
        line("ingest"),
        format!("ingest fastapi serving 4 galaxy:analytics {URL}")
    );
    assert_eq!(
        line("ops"),
        format!("ops fastapi serving 4 steward:night-shift {URL}")
    );
    for (name, owner) in [
        ("ingest", "galaxy:analytics"),
        ("ops", "steward:night-shift"),
    ] {
        let shown = status(&["-s", name]);
        assert!(
            shown.stdout.contains(&format!("\nowner:    {owner}\n")),
            "{shown:#?}"
        );
    }

    // `--json` passes the fields on. A kind it does not know is `unknown`.
    let page: serde_json::Value = status(&["--all", "--json"]).parse();
    let one: serde_json::Value = status(&["-s", "ingest", "--json"]).parse();
    for shown in [&page["items"][0], &one["space"]] {
        assert_eq!(shown["owner"], "galaxy:analytics");
        assert_eq!(shown["owner_kind"], "galaxy");
        assert_eq!(shown["galaxy"], "analytics");
    }
    let other: serde_json::Value = status(&["-s", "ops", "--json"]).parse();
    for shown in [&page["items"][1], &other["space"]] {
        assert_eq!(shown["owner"], "steward:night-shift");
        assert_eq!(shown["owner_kind"], "unknown");
        assert_eq!(shown.get("galaxy"), None);
    }
}

#[test]
fn an_owner_text_cannot_steer_the_terminal() {
    // Colours, a line of its own, a mark that turns the text round, and an
    // invisible character: each is shown as a space.
    let owner = "galaxy:a\u{1b}[31mb\nname: c\rd\u{202e}e\u{200b}f";
    let shown = "galaxy:a [31mb name: c d e f";
    let mut answer = serde_json::to_value(space(1, Some(4))).unwrap();
    answer["owner"] = owner.into();
    answer["owner_kind"] = "galaxy".into();
    let mock = Mock::start(move |r| {
        if r.is("GET", "/api/v1/spaces") {
            let page = serde_json::json!({"items": [&answer], "next": null});
            return Some(Reply::Json(200, page));
        }
        if r.is("GET", "/api/v1/spaces/demo") {
            return Some(Reply::Json(200, answer.clone()));
        }
        let none = serde_json::json!({"items": [], "next": null});
        r.is("GET", "/api/v1/spaces/demo/instances")
            .then_some(Reply::Json(200, none))
    });
    let home = Home::new();
    let status = |args: &[&str]| run(home.signed_in(&mock).arg("status").args(args), "").expect(0);
    let one = status(&["-s", "demo"]);
    assert!(
        one.stdout.contains(&format!("\nowner:    {shown}\n")),
        "{one:#?}"
    );
    let list = status(&["--all"]);
    assert_eq!(list.stdout.lines().count(), 2, "{list:#?}");
    assert!(list.stdout.contains(&format!("  {shown}  ")), "{list:#?}");
    // For a program the text is passed on as it is.
    let json: serde_json::Value = status(&["-s", "demo", "--json"]).parse();
    assert_eq!(json["space"]["owner"], owner);
}

// ----- openseat galaxy (galaxies, GX1) -----

fn a_galaxy(name: &str, title: &str, revision: i64) -> serde_json::Value {
    serde_json::json!({
        "id": "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a62", "name": name, "title": title,
        "description": "Reports of the team.", "revision": revision,
        "created_at": "2026-12-24T12:00:00.000Z",
        "bounds": {"max_spaces": 100, "max_volumes": 10, "volume_quota": 214_748_364_800_u64},
        "counts": {"spaces": 2, "volumes": 1, "quota_used": 53_687_091_200_u64},
        "my_galaxy_permissions": ["galaxy.members.manage", "galaxy.open"],
    })
}

/// A Hub with the galaxies `analytics` and `finance`. `gown` owns the first,
/// and the group `team` is a member of it. An account called `team` is not.
fn galaxy_mock() -> Mock {
    Mock::start(|r| {
        const MEMBERS: &str = "/api/v1/galaxies/analytics/members";
        // A Hub of the release before volumes.
        if r.path == VOLUMES {
            return None;
        }
        if r.is("GET", "/api/v1/galaxies") {
            // Two pages.
            let (item, next) = if r.query.contains("after=") {
                (a_galaxy("finance", "Finance", 1), None)
            } else {
                (a_galaxy("analytics", "Analytics", 3), Some("analytics"))
            };
            return json(200, &serde_json::json!({"items": [item], "next": next}));
        }
        if r.is("POST", "/api/v1/galaxies") {
            let body: CreateGalaxy = r.json();
            let title = body.title.as_deref().unwrap_or("");
            return json(201, &a_galaxy(body.name.as_str(), title, 1));
        }
        if r.path == "/api/v1/galaxies/analytics" {
            return match r.method.as_str() {
                "GET" => json(200, &a_galaxy("analytics", "Analytics", 3)),
                "PATCH" => {
                    let body: UpdateGalaxy = r.json();
                    let title = body.title.unwrap_or_else(|| "Analytics".into());
                    json(200, &a_galaxy("analytics", &title, 4))
                }
                "DELETE" => Some(Reply::Empty(204)),
                _ => None,
            };
        }
        if r.is("GET", MEMBERS) {
            return json(
                200,
                &serde_json::json!([
                    {"kind": "user", "name": "gown", "role": "owner", "revision": 7},
                    {"kind": "group", "name": "team", "role": "member", "revision": 5},
                ]),
            );
        }
        if let Some(rest) = r.path.strip_prefix(&format!("{MEMBERS}/")) {
            let (kind, name) = rest.split_once('/').unwrap();
            return match r.method.as_str() {
                "PUT" => {
                    let body: PutMember = r.json();
                    let made = serde_json::json!({
                        "kind": kind, "name": name, "role": body.role, "revision": 9,
                    });
                    json(200, &made)
                }
                "DELETE" if name == "gown" => error(
                    ErrorCode::GalaxyLastOwner,
                    "`gown` is the last owner of `analytics`.",
                ),
                "DELETE" => Some(Reply::Empty(204)),
                _ => None,
            };
        }
        if r.path.starts_with("/api/v1/galaxies/") {
            return error(ErrorCode::GalaxyNotFound, "There is no galaxy `nosuch`.");
        }
        None
    })
}

fn galaxy(mock: &Mock, args: &[&str], input: &str) -> common::Ran {
    let home = Home::new();
    run(home.signed_in(mock).arg("galaxy").args(args), input)
}

/// The words of the line that starts with `first`.
fn words_of(text: &str, first: &str) -> Vec<String> {
    text.lines()
        .map(|l| l.split_whitespace().map(str::to_owned).collect::<Vec<_>>())
        .find(|words| words.first().is_some_and(|w| w == first))
        .unwrap_or_else(|| panic!("no line starts with {first}: {text}"))
}

#[test]
fn a_galaxy_is_created_with_what_was_given() {
    let mock = galaxy_mock();
    let ran = galaxy(&mock, &["create", "analytics"], "").expect(0);
    assert_eq!(words_of(&ran.stdout, "galaxy:"), ["galaxy:", "analytics"]);
    galaxy(
        &mock,
        &[
            "create",
            "analytics",
            "--title",
            "Analytics",
            "--description",
            "Reports.",
            "--owner",
            "gown",
        ],
        "",
    )
    .expect(0);
    let sent = mock.calls("POST", "/api/v1/galaxies");
    // What was not given is not sent, so that the Hub decides.
    let bare: serde_json::Value = sent[0].json();
    assert_eq!(bare, serde_json::json!({"name": "analytics"}));
    let full: CreateGalaxy = sent[1].json();
    assert_eq!(full.title.as_deref(), Some("Analytics"));
    assert_eq!(full.description.as_deref(), Some("Reports."));
    assert_eq!(full.owner.as_deref(), Some("gown"));
    // A name that no galaxy can have is a mistake of the command.
    let before = mock.requests().len();
    let ran = galaxy(&mock, &["create", "a--b"], "").expect(2);
    assert!(ran.stderr.contains("not a valid galaxy name"), "{ran:#?}");
    assert_eq!(mock.requests().len(), before, "nothing is sent");
}

/// On a server with galaxies turned off every command about them says so, and
/// looks for nothing first. A server of before the field has them.
#[test]
fn a_server_without_galaxies_is_said_to_have_none() {
    let off = openseat_types::api::meta::Meta {
        galaxies: false,
        ..common::meta()
    };
    let mock = Mock::start_with_meta(off, |_| None);
    let home = Home::new();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("openseat.toml"),
        "schema_version = 1\n[space]\nname = \"demo\"\ntype = \"static\"\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("index.html"), "x").unwrap();
    for args in [
        &["galaxy", "list"][..],
        &["galaxy", "create", "analytics"],
        &["galaxy", "show", "analytics"],
        &["galaxy", "volume", "list", "analytics"],
        &["spaces", "offers"],
        &[
            "spaces",
            "move",
            "demo",
            "--to-galaxy",
            "analytics",
            "--yes",
        ],
        &[
            "admin",
            "galaxies",
            "bounds",
            "analytics",
            "--max-spaces",
            "5",
        ],
        &["deploy", "--galaxy", "analytics"],
    ] {
        let mut command = home.signed_in(&mock);
        let ran = run(command.args(args).current_dir(dir.path()), "").expect(1);
        for word in [
            "galaxy.turned_off",
            "Galaxies are turned off on this Hub.",
            "`galaxies.enabled`",
        ] {
            assert!(ran.stderr.contains(word), "{args:?}, {word}: {ran:#?}");
        }
    }
    let asked = mock.requests();
    assert!(asked.iter().all(|r| r.path == "/api/v1/meta"), "{asked:#?}");
}

#[test]
fn the_galaxies_are_listed_page_by_page() {
    let mock = galaxy_mock();
    let ran = galaxy(&mock, &["list"], "").expect(0);
    assert_eq!(
        words_of(&ran.stdout, "NAME"),
        ["NAME", "TITLE", "SPACES", "VOLUMES"]
    );
    assert_eq!(
        words_of(&ran.stdout, "analytics"),
        ["analytics", "Analytics", "2", "1"]
    );
    assert_eq!(words_of(&ran.stdout, "finance")[1], "Finance");
    let queries: Vec<_> = mock
        .calls("GET", "/api/v1/galaxies")
        .into_iter()
        .map(|r| r.query)
        .collect();
    assert_eq!(queries, ["limit=200", "limit=200&after=analytics"]);
    let page: Page<Galaxy> = galaxy(&mock, &["list", "--json"], "").expect(0).parse();
    assert_eq!(page.items.len(), 2);

    // No galaxy one may open.
    let none = Mock::start(|r| {
        r.is("GET", "/api/v1/galaxies")
            .then(|| json(200, &serde_json::json!({"items": [], "next": null})))
            .flatten()
    });
    let ran = galaxy(&none, &["list"], "").expect(0);
    assert_eq!(ran.stdout, "NAME  TITLE  SPACES  VOLUMES\n");
    let page: serde_json::Value = galaxy(&none, &["list", "--json"], "").expect(0).parse();
    assert_eq!(page, serde_json::json!({"items": [], "next": null}));
}

#[test]
fn a_galaxy_is_shown_with_its_bounds_and_members() {
    let mock = galaxy_mock();
    let ran = galaxy(&mock, &["show", "analytics"], "").expect(0);
    for line in [
        "galaxy:      analytics",
        "title:       Analytics",
        "description: Reports of the team.",
        "revision:    3",
        "spaces:      2 of at most 100",
        "volumes:     1 of at most 10",
        "storage:     50.0 GiB of at most 200.0 GiB",
        "you may:     galaxy.members.manage, galaxy.open",
    ] {
        assert!(ran.stdout.lines().any(|l| l == line), "{line}: {ran:#?}");
    }
    assert_eq!(words_of(&ran.stdout, "user"), ["user", "gown", "owner"]);
    assert_eq!(words_of(&ran.stdout, "group"), ["group", "team", "member"]);
    let shown: serde_json::Value = galaxy(&mock, &["show", "analytics", "--json"], "")
        .expect(0)
        .parse();
    assert_eq!(shown["galaxy"]["revision"], 3);
    assert_eq!(shown["members"][0]["name"], "gown");

    let ran = galaxy(&mock, &["show", "nosuch"], "").expect(1);
    assert!(ran.stderr.contains("galaxy.not_found"), "{ran:#?}");
    assert!(ran.stderr.contains("openseat galaxy list"), "{ran:#?}");
}

/// Its volumes are listed with it. A Hub of an earlier release has no route
/// for them, and the rest is shown.
#[test]
fn a_galaxy_is_shown_with_its_volumes_where_the_hub_has_them() {
    let ran = galaxy(&galaxy_mock(), &["show", "analytics"], "").expect(0);
    assert!(!ran.stdout.contains("volumes:\n"), "{ran:#?}");
    let shown: serde_json::Value = galaxy(&galaxy_mock(), &["show", "analytics", "--json"], "")
        .expect(0)
        .parse();
    assert!(shown.get("volumes").is_none(), "{shown}");

    let with = |answer: fn() -> Option<Reply>| {
        Mock::start(move |r| match r.path.as_str() {
            "/api/v1/galaxies/analytics" => json(200, &a_galaxy("analytics", "Analytics", 3)),
            "/api/v1/galaxies/analytics/members" => json(200, &serde_json::json!([])),
            VOLUMES => answer(),
            _ => None,
        })
    };
    let mock = with(|| json(200, &serde_json::json!([a_volume("ready")])));
    let ran = galaxy(&mock, &["show", "analytics"], "").expect(0);
    assert!(ran.stdout.contains("volumes:\nNAME"), "{ran:#?}");
    assert_eq!(words_of(&ran.stdout, "shared")[1], "systemd");
    let shown: serde_json::Value = galaxy(&mock, &["show", "analytics", "--json"], "")
        .expect(0)
        .parse();
    assert_eq!(shown["volumes"][0]["name"], "shared");
    // Any other failure is one.
    let mock = with(|| error(ErrorCode::AuthForbidden, "You may not see them."));
    let ran = galaxy(&mock, &["show", "analytics"], "").expect(3);
    assert!(ran.stderr.contains("auth.forbidden"), "{ran:#?}");
}

#[test]
fn a_galaxy_is_edited_at_the_revision_read() {
    let mock = galaxy_mock();
    let ran = galaxy(&mock, &["edit", "analytics", "--title", "Numbers"], "").expect(0);
    assert_eq!(words_of(&ran.stdout, "title:"), ["title:", "Numbers"]);
    // An empty text is a text: it clears the description.
    galaxy(&mock, &["edit", "analytics", "--description", ""], "").expect(0);
    let sent = mock.calls("PATCH", "/api/v1/galaxies/analytics");
    assert_eq!(sent[0].header("if-match"), Some("3"));
    let bodies: Vec<serde_json::Value> = sent.iter().map(Recorded::json).collect();
    assert_eq!(bodies[0], serde_json::json!({"title": "Numbers"}));
    assert_eq!(bodies[1], serde_json::json!({"description": ""}));
    // Nothing to change is a mistake of the command.
    let before = mock.requests().len();
    let ran = galaxy(&mock, &["edit", "analytics"], "").expect(2);
    assert!(ran.stderr.contains("--title"), "{ran:#?}");
    assert_eq!(mock.requests().len(), before, "nothing is sent");
}

#[test]
fn a_galaxy_is_deleted_only_after_a_yes() {
    let mock = galaxy_mock();
    const PATH: &str = "/api/v1/galaxies/analytics";
    // No terminal and no `-y`: standard input ends without an answer.
    for input in ["", "n\n"] {
        let ran = galaxy(&mock, &["delete", "analytics"], input).expect(2);
        assert!(
            ran.stderr
                .contains("Delete the galaxy `analytics`? This cannot be undone. [y/N]"),
            "{ran:#?}"
        );
        assert!(ran.stderr.contains("nothing was deleted"), "{ran:#?}");
    }
    assert!(mock.calls("DELETE", PATH).is_empty());
    let ran = galaxy(&mock, &["delete", "analytics"], "y\n").expect(0);
    assert!(ran.stdout.contains("Deleted galaxy analytics."), "{ran:#?}");
    let ran = galaxy(&mock, &["delete", "analytics", "-y", "--json"], "").expect(0);
    let answer: serde_json::Value = ran.parse();
    assert_eq!(answer, serde_json::json!({"deleted": "galaxy analytics"}));
    let sent = mock.calls("DELETE", PATH);
    assert_eq!(sent.len(), 2);
    // At the revision that was read before the question, asked or not.
    for request in &sent {
        assert_eq!(request.header("if-match"), Some("3"));
    }
    // A galaxy that is not there needs no answer.
    let ran = galaxy(&mock, &["delete", "nosuch"], "").expect(1);
    assert!(!ran.stderr.contains("[y/N]"), "{ran:#?}");
}

#[test]
fn a_change_of_a_galaxy_meanwhile_is_tried_once_more_but_not_for_a_deletion() {
    let reads = AtomicUsize::new(0);
    let mock = Mock::start(move |r| {
        if r.is("GET", "/api/v1/galaxies/analytics") {
            let revision = 3 + reads.fetch_add(1, Ordering::SeqCst) as i64;
            return json(200, &a_galaxy("analytics", "Analytics", revision));
        }
        if r.is("PATCH", "/api/v1/galaxies/analytics") && r.header("if-match") == Some("4") {
            return json(200, &a_galaxy("analytics", "Numbers", 5));
        }
        r.path
            .starts_with("/api/v1/galaxies")
            .then(|| error(ErrorCode::ConflictRevision, "It was changed meanwhile."))
            .flatten()
    });
    galaxy(&mock, &["edit", "analytics", "--title", "Numbers"], "").expect(0);
    assert_eq!(mock.calls("PATCH", "/api/v1/galaxies/analytics").len(), 2);
    // Once more, and not again: the third revision is refused too.
    let ran = galaxy(&mock, &["edit", "analytics", "--title", "Numbers"], "").expect(1);
    assert!(ran.stderr.contains("conflict.revision"), "{ran:#?}");
    assert_eq!(mock.calls("PATCH", "/api/v1/galaxies/analytics").len(), 4);
    // Who said yes said it to the galaxy as it was.
    let ran = galaxy(&mock, &["delete", "analytics", "-y"], "").expect(1);
    assert!(ran.stderr.contains("conflict.revision"), "{ran:#?}");
    assert_eq!(mock.calls("DELETE", "/api/v1/galaxies/analytics").len(), 1);
}

#[test]
fn the_members_of_a_galaxy_are_listed() {
    let mock = galaxy_mock();
    let ran = galaxy(&mock, &["members", "list", "analytics"], "").expect(0);
    assert_eq!(words_of(&ran.stdout, "KIND"), ["KIND", "NAME", "ROLE"]);
    assert_eq!(words_of(&ran.stdout, "group"), ["group", "team", "member"]);
    let members: Vec<GalaxyMember> = galaxy(&mock, &["members", "list", "analytics", "--json"], "")
        .expect(0)
        .parse();
    assert_eq!(members[0].role, "owner");
}

#[test]
fn a_member_is_added_once_and_then_given_roles() {
    let mock = galaxy_mock();
    let members = |args: &[&str]| galaxy(&mock, &[&["members"], args].concat(), "");
    const PATH: &str = "/api/v1/galaxies/analytics/members";
    // A user and a group of one name are two principals: `team` the group is
    // a member, `team` the user is not.
    let ran = members(&["add", "analytics", "--user", "team", "--role", "publisher"]).expect(0);
    assert!(
        ran.stdout
            .contains("The user `team` is now `publisher` in the galaxy `analytics`."),
        "{ran:#?}"
    );
    let sent = mock.calls("PUT", &format!("{PATH}/user/team"));
    assert_eq!(sent[0].json::<PutMember>().role, "publisher");
    // `0`: there is none, so a member made meanwhile is not changed.
    assert_eq!(sent[0].header("if-match"), Some("0"));

    // Adding a member again must not change its role in passing.
    let ran = members(&["add", "analytics", "--group", "team", "--role", "admin"]).expect(2);
    assert!(
        ran.stderr.contains(
            "the group `team` is already a member of `analytics`, as `member`. To change its role, \
             use `openseat galaxy members role`"
        ),
        "{ran:#?}"
    );
    // And a role is not given to who is no member.
    let ran = members(&["role", "analytics", "--user", "gmem", "--role", "admin"]).expect(2);
    assert!(
        ran.stderr.contains(
            "the user `gmem` is not a member of `analytics`. To add it, use `openseat galaxy \
             members add`"
        ),
        "{ran:#?}"
    );
    let puts = || {
        let all = mock.requests();
        all.into_iter().filter(|r| r.method == "PUT").count()
    };
    assert_eq!(puts(), 1, "neither was sent");

    let ran = members(&[
        "role",
        "analytics",
        "--group",
        "team",
        "--role",
        "admin",
        "--json",
    ])
    .expect(0);
    assert_eq!(ran.parse::<GalaxyMember>().role, "admin");
    let sent = mock.calls("PUT", &format!("{PATH}/group/team"));
    assert_eq!(sent[0].json::<PutMember>().role, "admin");
    assert_eq!(sent[0].header("if-match"), Some("5"));

    // A name is one part of the path, whatever is in it.
    members(&["add", "analytics", "--user", "a@b/c", "--role", "member"]).expect(0);
    assert_eq!(
        mock.calls("PUT", &format!("{PATH}/user/a%40b%2Fc")).len(),
        1
    );
}

#[test]
fn a_member_is_removed() {
    let mock = galaxy_mock();
    let remove = |args: &[&str]| {
        galaxy(
            &mock,
            &[&["members", "remove", "analytics"], args].concat(),
            "",
        )
    };
    const PATH: &str = "/api/v1/galaxies/analytics/members";
    let ran = remove(&["--group", "team"]).expect(0);
    assert!(
        ran.stdout
            .contains("The group `team` is no longer a member of the galaxy `analytics`."),
        "{ran:#?}"
    );
    assert_eq!(mock.calls("DELETE", &format!("{PATH}/group/team")).len(), 1);
    let sent = mock.calls("DELETE", &format!("{PATH}/group/team"));
    assert_eq!(sent[0].header("if-match"), Some("5"));
    let answer: serde_json::Value = remove(&["--group", "team", "--json"]).expect(0).parse();
    let was = serde_json::json!({"kind": "group", "name": "team", "role": "member", "revision": 5});
    assert_eq!(answer, serde_json::json!({"removed": was}));
    // The user of that name is no member.
    let ran = remove(&["--user", "team"]).expect(2);
    assert!(ran.stderr.contains("is not a member"), "{ran:#?}");
    assert!(
        mock.calls("DELETE", &format!("{PATH}/user/team"))
            .is_empty()
    );
    let ran = galaxy(&mock, &["members", "list", "nosuch"], "").expect(1);
    assert!(ran.stderr.contains("galaxy.not_found"), "{ran:#?}");
    assert!(!ran.stderr.contains("has no galaxies"), "{ran:#?}");
    // What the Hub refuses is shown with what to do.
    let ran = remove(&["--user", "gown"]).expect(1);
    assert!(ran.stderr.contains("galaxy.last_owner"), "{ran:#?}");
    assert!(ran.stderr.contains("openseat galaxy members"), "{ran:#?}");
}

#[test]
fn a_change_of_a_member_meanwhile_is_refused_and_not_tried_again() {
    let mock = Mock::start(|r| {
        if r.is("GET", "/api/v1/galaxies/analytics/members") {
            let team = serde_json::json!(
                {"kind": "group", "name": "team", "role": "member", "revision": 5}
            );
            return json(200, &[team]);
        }
        (r.method == "PUT" || r.method == "DELETE")
            .then(|| error(ErrorCode::ConflictRevision, "It was changed meanwhile."))
            .flatten()
    });
    let acts: [&[&str]; 3] = [
        &["add", "analytics", "--user", "gmem", "--role", "member"],
        &["role", "analytics", "--group", "team", "--role", "admin"],
        &["remove", "analytics", "--group", "team"],
    ];
    for (done, args) in acts.into_iter().enumerate() {
        let ran = galaxy(&mock, &[&["members"], args].concat(), "").expect(1);
        assert!(ran.stderr.contains("conflict.revision"), "{ran:#?}");
        assert!(ran.stderr.contains("run the command again"), "{ran:#?}");
        assert!(ran.stdout.is_empty(), "{ran:#?}");
        // One look and one request each.
        assert_eq!(mock.requests().len(), (done + 1) * 3, "{args:?}");
    }
}

/// `robot` is a kind of member that this `openseat` does not know: it is
/// listed with its word, and is neither the user nor the group of its name.
#[test]
fn a_member_of_a_later_kind_does_not_stop_the_list() {
    let mock = Mock::start(|r| {
        let robot = |kind: &str, role: &str| serde_json::json!({"kind": kind, "name": "r2", "role": role, "revision": 1});
        if r.is("GET", "/api/v1/galaxies/analytics/members") {
            return json(200, &[robot("robot", "member"), robot("group", "admin")]);
        }
        (r.method == "PUT")
            .then(|| json(200, &robot("user", "member")))
            .flatten()
    });
    let list = ["members", "list", "analytics"];
    let ran = galaxy(&mock, &list, "").expect(0);
    assert_eq!(words_of(&ran.stdout, "robot"), ["robot", "r2", "member"]);
    assert_eq!(words_of(&ran.stdout, "group"), ["group", "r2", "admin"]);
    let all: serde_json::Value = galaxy(&mock, &[&list[..], &["--json"]].concat(), "")
        .expect(0)
        .parse();
    assert_eq!(all[0]["kind"], "robot");
    let add = [
        "members",
        "add",
        "analytics",
        "--user",
        "r2",
        "--role",
        "member",
    ];
    galaxy(&mock, &add, "").expect(0);
}

#[test]
fn a_member_is_a_user_or_a_group_and_not_both() {
    let mock = galaxy_mock();
    let who: [&[&str]; 2] = [&[], &["--user", "gmem", "--group", "team"]];
    for named in who {
        for (act, role) in [
            ("add", &["--role", "member"][..]),
            ("role", &["--role", "member"][..]),
            ("remove", &[][..]),
        ] {
            let ran = galaxy(
                &mock,
                &[&["members", act, "analytics"], named, role].concat(),
                "",
            )
            .expect(2);
            assert!(
                ran.stderr.contains("--user <NAME>|--group <NAME>")
                    || ran.stderr.contains("cannot be used with '--group <NAME>'"),
                "{act} {named:?}: {ran:#?}"
            );
        }
    }
    // Who is added or changed gets a role that is named.
    for act in ["add", "role"] {
        let ran = galaxy(&mock, &["members", act, "analytics", "--user", "gmem"], "").expect(2);
        assert!(ran.stderr.contains("--role <ROLE>"), "{ran:#?}");
    }
    assert!(mock.requests().is_empty());
}

#[test]
fn a_hub_older_than_galaxies_says_so() {
    let commands: [&[&str]; 9] = [
        &["create", "analytics"],
        &["list"],
        &["show", "analytics"],
        &["edit", "analytics", "--title", "x"],
        &["delete", "analytics", "-y"],
        &["members", "list", "analytics"],
        &[
            "members",
            "add",
            "analytics",
            "--user",
            "a",
            "--role",
            "admin",
        ],
        &[
            "members",
            "role",
            "analytics",
            "--user",
            "a",
            "--role",
            "admin",
        ],
        &["members", "remove", "analytics", "--user", "a"],
    ];
    // The mock answers what a Hub answers at an address it does not have.
    let mock = Mock::start(|_| None);
    for args in commands {
        let ran = galaxy(&mock, args, "").expect(1);
        assert!(
            ran.stderr.contains("this Hub has no galaxies"),
            "{args:?}: {ran:#?}"
        );
    }
    let ran = galaxy(&mock, &["list", "--json"], "").expect(1);
    let shown: serde_json::Value = serde_json::from_str(&ran.stderr).unwrap();
    assert_eq!(shown["error"]["code"], "request.not_found");
    // Who has to act is the operator, as the message says.
    assert_eq!(shown["error"]["fault"], "operator");

    // A Hub that has galaxies answers the same code for an account that is
    // not there; its own words are shown.
    let mock = Mock::start(|r| {
        r.is("GET", "/api/v1/galaxies")
            .then(|| json(200, &serde_json::json!({"items": [], "next": null})))
            .flatten()
            .or_else(|| {
                r.is("POST", "/api/v1/galaxies")
                    .then(|| error(ErrorCode::RequestNotFound, "There is no user `nobody`."))
                    .flatten()
            })
    });
    let ran = galaxy(&mock, &["create", "analytics", "--owner", "nobody"], "").expect(1);
    assert!(
        ran.stderr.contains("There is no user `nobody`."),
        "{ran:#?}"
    );
    assert!(!ran.stderr.contains("has no galaxies"), "{ran:#?}");
}

#[test]
fn a_galaxys_texts_cannot_steer_the_terminal() {
    let text = "a\u{1b}[31mb\nrole: c\u{202e}d";
    let shown = "a [31mb role: c d";
    let mock = Mock::start(move |r| {
        let mut one = a_galaxy("analytics", text, 3);
        one["description"] = text.into();
        one["my_galaxy_permissions"] = serde_json::json!([text]);
        let member = serde_json::json!({"kind": "user", "name": text, "role": text, "revision": 1});
        if r.is("GET", "/api/v1/galaxies") {
            return json(200, &serde_json::json!({"items": [one], "next": null}));
        }
        if r.is("GET", "/api/v1/galaxies/analytics") {
            return json(200, &one);
        }
        if r.is("GET", "/api/v1/galaxies/analytics/members") {
            return json(200, &[member]);
        }
        r.path
            .starts_with("/api/v1/galaxies/analytics/members/")
            .then(|| json(200, &member))
            .flatten()
    });
    let add = [
        "members",
        "add",
        "analytics",
        "--user",
        "gmem",
        "--role",
        "member",
    ];
    for (args, times) in [
        (&["list"][..], 1),
        (&["show", "analytics"][..], 5),
        (&["members", "list", "analytics"][..], 2),
        (&add[..], 2),
    ] {
        let ran = galaxy(&mock, args, "").expect(0);
        assert_eq!(ran.stdout.matches(shown).count(), times, "{ran:#?}");
        assert!(!ran.all().contains(['\u{1b}', '\u{202e}']), "{ran:#?}");
    }

    // In a refusal too.
    let mock = Mock::start(move |r| {
        let known = serde_json::json!(
            {"kind": "user", "name": "gmem", "role": text, "revision": 1}
        );
        r.is("GET", "/api/v1/galaxies/analytics/members")
            .then(|| json(200, &[known]))
            .flatten()
    });
    let ran = galaxy(&mock, &add, "").expect(2);
    assert!(ran.stderr.contains(&format!("as `{shown}`.")), "{ran:#?}");
}

#[test]
fn a_galaxy_one_may_do_nothing_in_shows_a_dash() {
    let mock = Mock::start(|r| {
        let mut one = a_galaxy("analytics", "Analytics", 3);
        one["my_galaxy_permissions"] = serde_json::json!([]);
        if r.is("GET", "/api/v1/galaxies/analytics") {
            return json(200, &one);
        }
        r.is("GET", "/api/v1/galaxies/analytics/members")
            .then(|| json(200, &serde_json::json!([])))
            .flatten()
    });
    let ran = galaxy(&mock, &["show", "analytics"], "").expect(0);
    assert!(ran.stdout.contains("\nyou may:     -\n"), "{ran:#?}");
}

#[test]
fn a_refusal_for_want_of_a_permission_names_the_token_too() {
    let mock = Mock::start(|r| {
        r.is("POST", "/api/v1/galaxies")
            .then(|| {
                error(
                    ErrorCode::AuthForbidden,
                    "This needs `server.galaxies.create`.",
                )
            })
            .flatten()
    });
    let ran = galaxy(&mock, &["create", "analytics"], "").expect(3);
    assert!(
        ran.stderr.contains("or use a token whose scope covers it"),
        "{ran:#?}"
    );
    let help = galaxy(&mock, &["create", "--help"], "").expect(0).stdout;
    let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(help.contains("`openseat login --admin`"), "{help}");
    assert!(help.contains("`server.galaxies.create`"), "{help}");
}

/// A Hub with the seeded galaxy roles beside a space and a server role.
fn galaxy_roles_mock() -> Mock {
    let mut admin = a_role("galaxy", "admin", &["galaxy.open"], 2);
    admin["space_role"] = "owner".into();
    let roles = [
        a_role("server", "admin", &["*"], 1),
        a_role("server", "auditor", &[], 1),
        a_role("space", "auditor", &["space.open"], 1),
        a_role("space", "owner", &["*"], 1),
        admin,
        a_role("galaxy", "auditor", &["galaxy.open"], 1),
        a_role("galaxy", "owner", &["*"], 1),
        a_role("orbit", "owner", &["*"], 1),
        a_role("orbit", "pilot", &[], 1),
        a_role("comet", "pilot", &[], 1),
    ];
    Mock::start(move |r| {
        if r.is("GET", "/api/v1/permissions") {
            return json(
                200,
                &serde_json::json!({"items": [
                    {"name": "galaxy.open", "kind": "galaxy", "class": "read",
                     "description": "Open the galaxy."},
                ], "next": null}),
            );
        }
        if r.is("GET", "/api/v1/roles") {
            return json(200, &serde_json::json!({"items": roles, "next": null}));
        }
        if r.is("POST", "/api/v1/roles") {
            let body: CreateRole = r.json();
            let mut made = a_role("galaxy", &body.name, &["galaxy.open"], 1);
            made["space_role"] = serde_json::to_value(&body.space_role).unwrap();
            return json(201, &made);
        }
        let (kind, name) = r.path.strip_prefix("/api/v1/roles/")?.split_once('/')?;
        let found = roles
            .iter()
            .find(|role| role["kind"] == kind && role["name"] == name);
        json(200, found?)
    })
}

#[test]
fn a_galaxy_role_is_made_and_edited_with_its_space_role() {
    let mock = galaxy_roles_mock();
    let home = Home::new();
    let roles = |args: &[&str]| {
        run(
            home.signed_in(&mock).args(["admin", "roles"]).args(args),
            "",
        )
    };
    let ran = roles(&[
        "create",
        "deployer",
        "--kind",
        "galaxy",
        "--permission",
        "galaxy.open",
        "--space-role",
        "collaborator",
    ])
    .expect(0);
    assert!(
        ran.stdout.contains("\nspace role:  collaborator\n"),
        "{ran:#?}"
    );
    let body: CreateRole = mock.calls("POST", "/api/v1/roles")[0].json();
    assert_eq!(body.space_role.as_deref(), Some("collaborator"));
    assert_eq!((body.reach, body.every_space), (None, None));

    const ADMIN: [&str; 4] = ["edit", "admin", "--kind", "galaxy"];
    let ran = roles(&[&ADMIN[..], &["--space-role", "viewer", "-y"]].concat()).expect(0);
    assert!(
        ran.all().contains("  space role: owner -> viewer"),
        "{ran:#?}"
    );
    let ran = roles(&[&ADMIN[..], &["--no-space-role", "-y"]].concat()).expect(0);
    assert!(ran.all().contains("  space role: owner -> -"), "{ran:#?}");
    roles(&[&ADMIN[..], &["--description", "x", "-y"]].concat()).expect(0);
    let sent = mock.calls("PATCH", "/api/v1/roles/galaxy/admin");
    let bodies: Vec<serde_json::Value> = sent.iter().map(Recorded::json).collect();
    assert_eq!(bodies[0], serde_json::json!({"space_role": "viewer"}));
    assert_eq!(bodies[1], serde_json::json!({"space_role": null}));
    assert_eq!(bodies[2], serde_json::json!({"description": "x"}));
    // Not both at once.
    let both = ["--space-role", "viewer", "--no-space-role", "-y"];
    let ran = roles(&[&ADMIN[..], &both].concat()).expect(2);
    assert!(ran.stderr.contains("cannot be used with"), "{ran:#?}");

    // Only a galaxy role has a space role to show, and `-` when it has none.
    let ran = roles(&["show", "auditor", "--kind", "galaxy"]).expect(0);
    assert!(ran.stdout.contains("\nspace role:  -\n"), "{ran:#?}");
    let ran = roles(&["show", "auditor", "--kind", "space"]).expect(0);
    assert!(!ran.stdout.contains("space role:"), "{ran:#?}");
}

#[test]
fn a_name_that_several_kinds_have_names_each_of_them() {
    let mock = galaxy_roles_mock();
    let home = Home::new();
    for (name, says) in [
        (
            "auditor",
            "`auditor` is a server role, a space role and a galaxy role. Say which with \
             `--kind server`, `--kind space` or `--kind galaxy`.",
        ),
        (
            "admin",
            "`admin` is a server role and a galaxy role. Say which with `--kind server` or \
             `--kind galaxy`.",
        ),
        // A kind this `openseat` does not know is named, and not offered.
        (
            "owner",
            "`owner` is a space role, a galaxy role and a role of the kind `orbit`. Say which with \
             `--kind space` or `--kind galaxy`.",
        ),
        // Nothing to offer.
        (
            "pilot",
            "`pilot` is a role of the kind `orbit` and a role of the kind `comet`, which this \
             `openseat` does not know. Use the release of the Hub.",
        ),
    ] {
        let ran = run(
            home.signed_in(&mock).args(["admin", "roles", "show", name]),
            "",
        )
        .expect(2);
        assert!(ran.stderr.contains(says), "{ran:#?}");
    }
}

// ----- uploaded programs (RS6, P8) -----

fn uploaded(sha256: &str, arch: &str, linking: &str, glibc: Option<&str>) -> Program {
    Program::Uploaded {
        sha256: sha256.into(),
        size: 6_501_171,
        arch: arch.into(),
        linking: linking.into(),
        glibc: glibc.map(Into::into),
    }
}

fn a_version(number: u32, active: bool, program: Option<Program>) -> Version {
    Version {
        id: VersionId::new(),
        number,
        bundle_id: BundleId::new(),
        active,
        interpreter_version: None,
        source: None,
        trigger: Default::default(),
        created_at: ts(),
        backend: None,
        image: None,
        not_understood: None,
        program,
    }
}

/// The space `demo`, which serves the version `active` of `versions`; two of
/// them are on a page.
fn versions_mock(active: Option<u32>, versions: Vec<Version>) -> Mock {
    Mock::start(move |r| {
        if r.is("GET", "/api/v1/spaces/demo/versions") {
            let first = r.query == "limit=200";
            assert!(first || r.query == "limit=200&after=more", "{}", r.query);
            let at = versions.len().min(2);
            let (items, next) = match first {
                true => (
                    &versions[..at],
                    (at < versions.len()).then(|| "more".into()),
                ),
                false => (&versions[at..], None),
            };
            let items = items.to_vec();
            return json(200, &Page { items, next });
        }
        if r.is("GET", "/api/v1/spaces/demo") {
            return json(200, &space(1, active));
        }
        r.is("GET", "/api/v1/spaces/demo/instances")
            .then(|| json(200, &Page::<()>::last(Vec::new())))
            .flatten()
    })
}

#[test]
fn versions_and_status_say_where_the_program_came_from() {
    let hash = "0123456789abcdef".repeat(4);
    let built = |toolchain: Option<&str>| Program::Built {
        toolchain: toolchain.map(Into::into),
    };
    let cases = [
        (
            Some(uploaded(&hash, "x86_64", "static", None)),
            Some("uploaded, sha256 0123456789ab…, 6.2 MiB"),
        ),
        (Some(built(Some("1.97.0"))), Some("built, Rust 1.97.0")),
        (
            Some(built(None)),
            Some("built, Rust of a version that is not known"),
        ),
        (
            Some(Program::Elixir {
                elixir: Some("1.18.4".into()),
                otp: Some("27.3.4".into()),
            }),
            Some("built, Elixir 1.18.4, Erlang/OTP 27.3.4"),
        ),
        (
            Some(Program::Elixir {
                elixir: Some("1.18.4".into()),
                otp: None,
            }),
            Some("built, Elixir 1.18.4"),
        ),
        (
            Some(Program::Elixir {
                elixir: None,
                otp: None,
            }),
            Some("built, Elixir of a version that is not known"),
        ),
        (
            Some(Program::Unknown),
            Some("of a kind that this `openseat` does not know"),
        ),
        // A version that runs with an interpreter.
        (None, None),
    ];
    let home = Home::new();
    // The newest version first; each is the active one in turn, also when
    // it is not on the first page.
    let count = u32::try_from(cases.len()).unwrap();
    for (at, (program, says)) in cases.iter().enumerate() {
        let versions: Vec<_> = (0..count)
            .zip(&cases)
            .map(|(i, (p, _))| a_version(count - i, i as usize == at, p.clone()))
            .collect();
        let active = versions[at].number;
        let mock = versions_mock(Some(active), versions.clone());

        let ran = run(home.signed_in(&mock).args(["status", "-s", "demo"]), "").expect(0);
        let lines: Vec<_> = ran
            .stdout
            .lines()
            .filter(|l| l.starts_with("program:"))
            .collect();
        let expected: Vec<_> = says.iter().map(|s| format!("program:  {s}")).collect();
        assert_eq!(lines, expected, "{ran:#?}");
        assert_eq!(ran.stderr, "", "{ran:#?}");

        let ran = run(
            home.signed_in(&mock)
                .args(["status", "-s", "demo", "--json"]),
            "",
        )
        .expect(0);
        let shown: serde_json::Value = ran.parse();
        assert_eq!(shown["program"], serde_json::to_value(program).unwrap());

        let ran = run(home.signed_in(&mock).args(["versions", "-s", "demo"]), "").expect(0);
        let mut lines = ran.stdout.lines();
        let header = lines.next().unwrap();
        let from = header.find("PROGRAM").expect(header);
        for ((_, says), line) in cases.iter().zip(lines) {
            let cell: String = line.chars().skip(from).collect();
            assert_eq!(cell.split("  ").next(), Some(says.unwrap_or("-")), "{line}");
        }

        let ran = run(
            home.signed_in(&mock)
                .args(["versions", "-s", "demo", "--json"]),
            "",
        )
        .expect(0);
        assert_eq!(ran.parse::<Page<Version>>().items, versions);
    }
}

/// The list is newest first, so `status` reads no page after the one that
/// holds the active version.
#[test]
fn status_stops_at_the_page_of_the_active_version() {
    let home = Home::new();
    let versions: Vec<_> = (1..=4).rev().map(|n| a_version(n, false, None)).collect();
    // Two versions are on a page.
    for (active, pages) in [(4, 1), (3, 1), (2, 2)] {
        let mock = versions_mock(Some(active), versions.clone());
        run(home.signed_in(&mock).args(["status", "-s", "demo"]), "").expect(0);
        let asked = mock.calls("GET", "/api/v1/spaces/demo/versions");
        assert_eq!(asked.len(), pages, "version {active}");
    }
}

/// A space without such a version has the table it always had.
#[test]
fn versions_without_a_program_have_no_column_for_it() {
    let mock = versions_mock(Some(1), vec![a_version(1, true, None)]);
    let home = Home::new();
    let ran = run(home.signed_in(&mock).args(["versions", "-s", "demo"]), "").expect(0);
    let header: Vec<_> = ran
        .stdout
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .collect();
    assert_eq!(
        header,
        [
            "VERSION",
            "INTERPRETER",
            "CREATED",
            "BUNDLE",
            "COMMIT",
            "BY",
            "BACKEND"
        ]
    );
}

#[test]
fn status_goes_on_without_the_versions() {
    let home = Home::new();
    let status = |mock: &Mock| run(home.signed_in(mock).args(["status", "-s", "demo"]), "");

    // Nothing is asked of a space that serves no version.
    let mock = versions_mock(None, Vec::new());
    assert_eq!(status(&mock).expect(0).stderr, "");
    assert!(mock.calls("GET", "/api/v1/spaces/demo/versions").is_empty());

    // Who may not list the versions, as who may not list the instances, is
    // shown the rest. Any other failure is said: the space may bring one.
    for (code, says) in [
        (ErrorCode::AuthForbidden, ""),
        (
            ErrorCode::AccessUnchecked,
            "warning: the versions of `demo` could not be read, so where its program came from is \
             not known\n",
        ),
    ] {
        let mock = Mock::start(move |r| {
            if r.is("GET", "/api/v1/spaces/demo/versions") {
                return error(code, "no");
            }
            if r.is("GET", "/api/v1/spaces/demo") {
                return json(200, &space(1, Some(4)));
            }
            r.is("GET", "/api/v1/spaces/demo/instances")
                .then(|| json(200, &Page::<()>::last(Vec::new())))
                .flatten()
        });
        let ran = status(&mock).expect(0);
        assert_eq!(ran.stderr, says, "{ran:#?}");
        assert!(ran.stdout.contains("version:  4\n"), "{ran:#?}");
        assert!(!ran.stdout.contains("program:"), "{ran:#?}");

        // For a program too: the key is there, and the warning is not among
        // the JSON of the standard output.
        let mut json = home.signed_in(&mock);
        let ran = run(json.args(["status", "-s", "demo", "--json"]), "").expect(0);
        assert_eq!(ran.stderr, says, "{ran:#?}");
        let shown: serde_json::Value = ran.parse();
        assert_eq!(shown.get("program"), Some(&serde_json::Value::Null));
    }
}

fn serves(name: &str, program: Program, deployed_by: Option<&str>) -> UploadedProgram {
    UploadedProgram {
        space: name.parse().unwrap(),
        version: 7,
        program,
        deployed_by: deployed_by.map(Into::into),
        deployed_at: ts(),
    }
}

/// A Hub whose list of uploaded programs is `items`, one on a page.
fn binaries_mock(items: Vec<UploadedProgram>) -> Mock {
    Mock::start(move |r| {
        if !r.is("GET", "/api/v1/admin/binaries") {
            return None;
        }
        let at = match r.query.strip_prefix("limit=200") {
            Some("") => 0,
            Some(after) => after.strip_prefix("&after=").unwrap().parse().unwrap(),
            None => panic!("unexpected query {}", r.query),
        };
        let next = (at + 1 < items.len()).then(|| (at + 1).to_string());
        let items = items.iter().skip(at).take(1).cloned().collect();
        json(200, &Page { items, next })
    })
}

#[test]
fn admin_binaries_lists_spaces_with_their_programs() {
    let home = Home::new();
    let hash = "0123456789abcdef".repeat(4);
    let items = vec![
        serves(
            "ingest",
            uploaded(&hash, "x86_64", "dynamic", Some("2.34")),
            Some("pub-owner"),
        ),
        // The account is gone.
        serves("sales", uploaded(&hash, "x86_64", "static", None), None),
        serves("spare", Program::Unknown, Some("mgr")),
    ];
    let mock = binaries_mock(items.clone());
    let list = |args: &[&str]| {
        let mut command = home.signed_in(&mock);
        run(command.args(["admin", "binaries"]).args(args), "").expect(0)
    };
    let ran = list(&[]);
    let rows: Vec<Vec<_>> = ran
        .stdout
        .lines()
        .map(|l| {
            l.split("  ")
                .map(str::trim)
                .filter(|w| !w.is_empty())
                .collect()
        })
        .collect();
    let program = "uploaded, sha256 0123456789ab…, 6.2 MiB";
    let at = ts().to_string();
    assert_eq!(
        rows,
        [
            vec![
                "SPACE",
                "VERSION",
                "PROGRAM",
                "ARCH",
                "LINKING",
                "GLIBC",
                "DEPLOYED BY",
                "DEPLOYED"
            ],
            vec![
                "ingest",
                "7",
                program,
                "x86_64",
                "dynamic",
                "2.34",
                "pub-owner",
                &at
            ],
            vec!["sales", "7", program, "x86_64", "static", "-", "-", &at],
            vec![
                "spare",
                "7",
                "of a kind that this `openseat` does not know",
                "-",
                "-",
                "-",
                "mgr",
                &at
            ],
        ],
        "{ran:#?}"
    );
    // The whole hash is there for a program that compares it.
    assert_eq!(
        list(&["--json"]).parse::<Page<UploadedProgram>>().items,
        items
    );

    let mock = binaries_mock(Vec::new());
    let list = |args: &[&str]| {
        let mut command = home.signed_in(&mock);
        run(command.args(["admin", "binaries"]).args(args), "").expect(0)
    };
    assert_eq!(
        list(&[]).stdout,
        "No space serves an uploaded program, of those you may open.\n"
    );
    let page: Page<UploadedProgram> = list(&["--json"]).parse();
    assert!(page.items.is_empty());
}

#[test]
fn a_hub_older_than_uploaded_programs_says_so() {
    let mock = Mock::start(|r| {
        r.is("GET", "/api/v1/admin/binaries")
            .then(|| {
                error(
                    ErrorCode::RequestNotFound,
                    "The Hub has nothing at this address.",
                )
            })
            .flatten()
    });
    let home = Home::new();
    let ran = run(home.signed_in(&mock).args(["admin", "binaries"]), "").expect(4);
    assert!(
        ran.stderr.contains("does not know uploaded programs"),
        "{ran:#?}"
    );
}

/// `admin status` names the spaces that serve an uploaded program while the
/// switch is off (RS-29), says when they were not read, and is silent
/// otherwise.
#[test]
fn admin_status_names_the_spaces_that_serve_while_switched_off() {
    let status = |spaces: &[&str], unknown: &[&str]| {
        let mut value = serde_json::json!({
            "node": {"id": "local", "host": "hub", "platform": "linux"},
            "backend": {"name": "main", "kind": "systemd", "protections": [], "ready": true},
            "database": {"kind": "sqlite", "available": true, "schema_version": 1},
            "versions": {"hub": "0.1.0", "api": ["v1"], "project_schema": [1], "plan": 1,
                "uv": null, "renv": null},
            "host_budget": {"instances": 0, "max_instances": 10, "memory": "0B",
                "max_memory": null},
            "content_mode": "subdomain",
            "warnings": [],
            "backends": [],
        });
        if !spaces.is_empty() {
            value["uploaded_programs_switched_off"] = serde_json::json!(spaces);
        }
        if !unknown.is_empty() {
            value["unknown"] = serde_json::json!(unknown);
        }
        value
    };
    let part = "uploaded_programs_switched_off";
    let note = "programs: note: `rust.allow_binary` is off, and these spaces, of those you may \
                open, serve an uploaded program: ingest, sales. They go on, and may be restarted \
                and configured. They cannot be deployed with such a program, rolled back to one, \
                rebuilt or moved until it is on";
    let not_read = "programs: UNKNOWN (which spaces serve an uploaded program while \
                    `rust.allow_binary` is off was not read)";
    let home = Home::new();
    for (answer, says) in [
        (status(&[], &[]), vec![]),
        (status(&["ingest", "sales"], &[]), vec![note]),
        (status(&[], &[part]), vec![not_read]),
        // Names of a read that did not end: both are said.
        (status(&["ingest", "sales"], &[part]), vec![not_read, note]),
    ] {
        let sent = answer.clone();
        let mock = Mock::start(move |r| {
            r.is("GET", "/api/v1/admin/status")
                .then(|| json(200, &answer))
                .flatten()
        });
        let ran = run(home.signed_in(&mock).args(["admin", "status"]), "").expect(0);
        let lines: Vec<_> = ran
            .stdout
            .lines()
            .filter(|l| l.starts_with("programs:") || l.contains("allow_binary"))
            .collect();
        assert_eq!(lines, says, "{ran:#?}");

        let ran = run(
            home.signed_in(&mock).args(["admin", "status", "--json"]),
            "",
        )
        .expect(0);
        let shown: serde_json::Value = ran.parse();
        assert_eq!(shown.get(part), sent.get(part));
    }
}

/// The galaxies without an owner, in the status and after a disable, and who
/// holds a galaxy role.
#[test]
fn a_deleted_account_names_the_galaxies_it_left_without_an_owner() {
    let left = serde_json::json!({"named": ["analytics"], "others": 2});
    let answer = left.clone();
    let mock = Mock::start(move |r| {
        if r.is("DELETE", "/api/v1/users/alice") {
            return json(200, &answer);
        }
        r.is("DELETE", "/api/v1/users/bob")
            .then_some(Reply::Empty(204))
    });
    let home = Home::new();
    let delete = |name: &str, more: &[&str]| {
        let args = ["admin", "users", "delete", name, "-y"];
        run(home.signed_in(&mock).args(args).args(more), "").expect(0)
    };
    assert_eq!(
        delete("alice", &[]).stdout,
        "Deleted user alice.\n\
         galaxies left without an owner: analytics, 2 you may not open\n"
    );
    let shown: serde_json::Value = delete("alice", &["--json"]).parse();
    assert_eq!(
        shown,
        serde_json::json!({"deleted": "user alice", "ownerless": left})
    );
    // An account that left none behind is deleted as before.
    assert_eq!(delete("bob", &[]).stdout, "Deleted user bob.\n");
    let shown: serde_json::Value = delete("bob", &["--json"]).parse();
    assert_eq!(shown, serde_json::json!({"deleted": "user bob"}));
}

#[test]
fn a_deleted_galaxy_role_says_how_many_members_moved() {
    let mock = Mock::start(|r| {
        if r.is("DELETE", "/api/v1/roles/galaxy/lead") {
            let moved = serde_json::json!({"users": 0, "groups": 0, "rules": 0, "members": 3});
            return json(200, &moved);
        }
        let mut lead = a_role("galaxy", "lead", &["galaxy.open"], 1);
        lead["holders"] = serde_json::json!({"users": 0, "groups": 0, "rules": 0,
            "spaces": 0, "members": 3, "galaxies": 2});
        if r.is("GET", "/api/v1/roles/galaxy/lead") {
            return json(200, &lead);
        }
        r.is("GET", "/api/v1/roles")
            .then(|| json(200, &serde_json::json!({"items": [&lead], "next": null})))
            .flatten()
    });
    let home = Home::new();
    let args = ["admin", "roles", "delete", "lead", "--kind", "galaxy", "-y"];
    let ran = run(
        home.signed_in(&mock)
            .args(args)
            .args(["--replace-with", "member"]),
        "",
    )
    .expect(0);
    assert_eq!(
        ran.stdout,
        "The galaxy role `lead` is held by 3 members in 2 galaxies.\n\
         They move to `member`.\n\
         Deleted the role `lead`. Moved 3 members to `member`.\n"
    );
}

#[test]
fn what_the_hub_says_of_galaxies_is_printed() {
    let home = Home::new();
    let mock = Mock::start(|r| {
        if r.is("GET", "/api/v1/admin/status") {
            return json(
                200,
                &serde_json::json!({
                    "node": {"id": "local", "host": "hub", "platform": "linux"},
                    "backend": {"name": "main", "kind": "systemd", "protections": [],
                        "ready": true},
                    "database": {"kind": "sqlite", "available": true, "schema_version": 1},
                    "versions": {"hub": "0.1.0", "api": ["v1"], "project_schema": [1],
                        "plan": 1, "uv": null, "renv": null},
                    "host_budget": {"instances": 0, "max_instances": 10, "memory": "0B",
                        "max_memory": null},
                    "content_mode": "subdomain", "warnings": [], "backends": [],
                    "ownerless": ["analytics", "finance"],
                }),
            );
        }
        let changes = r.is("PATCH", "/api/v1/users/alice");
        if changes || r.is("GET", "/api/v1/users/alice") {
            let mut alice = serde_json::to_value(user()).unwrap();
            if changes {
                alice["ownerless"] = serde_json::json!({"named": ["analytics"], "others": 2});
            }
            return json(200, &alice);
        }
        if r.is("GET", "/api/v1/permissions") {
            return json(200, &serde_json::json!({"items": [], "next": null}));
        }
        let one = r.is("GET", "/api/v1/roles/galaxy/member");
        if one || r.is("GET", "/api/v1/roles") {
            let mut member = a_role("galaxy", "member", &["galaxy.open"], 1);
            member["holders"] = serde_json::json!({"users": 0, "groups": 0, "rules": 0,
                "spaces": 0, "members": 3, "galaxies": 1});
            let listed = serde_json::json!({ "items": [&member], "next": null });
            return json(200, if one { &member } else { &listed });
        }
        None
    });
    for (args, line) in [
        (
            &["admin", "status"][..],
            "galaxies: note: no enabled account is an owner of these galaxies, of those you may \
             open: analytics, finance",
        ),
        (
            &["admin", "users", "update", "alice", "--disable"],
            "galaxies left without an owner: analytics, 2 you may not open",
        ),
        (
            &["admin", "roles", "show", "member", "--kind", "galaxy"],
            "holders:     3 members in 1 galaxy",
        ),
    ] {
        let ran = run(home.signed_in(&mock).args(args), "").expect(0);
        assert!(ran.stdout.lines().any(|l| l == line), "{ran:#?}");
    }
}

#[test]
fn a_programs_texts_cannot_steer_the_terminal() {
    let text = "a\u{1b}[31mb\nx: c\u{202e}d";
    let shown = "a [31mb x: c d";
    let home = Home::new();

    let program = uploaded(text, text, text, Some(text));
    let mock = binaries_mock(vec![serves("sales", program.clone(), Some(text))]);
    let ran = run(home.signed_in(&mock).args(["admin", "binaries"]), "").expect(0);
    assert_eq!(ran.stdout.lines().count(), 2, "{ran:#?}");
    // The architecture, the linking, the glibc and the account; twelve
    // characters of the hash.
    assert_eq!(ran.stdout.matches(shown).count(), 4, "{ran:#?}");
    assert!(ran.stdout.contains("sha256 a [31mb x: c…,"), "{ran:#?}");
    assert!(!ran.all().contains(['\u{1b}', '\u{202e}']), "{ran:#?}");

    let built = Program::Built {
        toolchain: Some(text.into()),
    };
    for (program, says) in [
        (program, "uploaded, sha256 a [31mb x: c…, 6.2 MiB"),
        (built, "built, Rust a [31mb x: c d"),
    ] {
        let mock = versions_mock(Some(1), vec![a_version(1, true, Some(program))]);
        for command in ["status", "versions"] {
            let ran = run(home.signed_in(&mock).args([command, "-s", "demo"]), "").expect(0);
            assert!(ran.stdout.contains(says), "{ran:#?}");
            assert!(!ran.all().contains(['\u{1b}', '\u{202e}']), "{ran:#?}");
        }
    }
}

/// A refusal at the request ends as the other refusals that are no `auth.*`
/// error, with the Hub's text of what to change.
#[test]
fn a_refused_program_is_shown_with_what_to_change() {
    let home = Home::new();
    let dir = fastapi_project(&home);
    let bundle_id = BundleId::new();
    for (code, message) in [
        (
            ErrorCode::BinaryNotAllowed,
            "an uploaded program may not be put into service: the token of this request does not \
             cover `space.deploy_binary` in the space `demo`. Use a token that does, or deploy \
             the source",
        ),
        // Refused for a setting that the space keeps: the file is not at
        // fault, and nothing says that it is.
        (
            ErrorCode::SettingsInvalid,
            "`[launch] command` must begin with `{env}/bin/hello`. This is one of the space's own \
             settings, which this deployment keeps, and they do not go with this version: change \
             them with `openseat settings set`, or deploy without keeping them",
        ),
    ] {
        let mock = Mock::start(move |r| {
            if r.is("GET", "/api/v1/spaces/demo") {
                return json(200, &space(1, Some(4)));
            }
            if r.is("POST", "/api/v1/spaces/demo/bundles") {
                let bundle = Bundle {
                    id: bundle_id,
                    content_hash: "ab".repeat(32),
                    existing: false,
                };
                return json(201, &bundle);
            }
            if r.is("POST", "/api/v1/spaces/demo/deployments")
                || r.is("POST", "/api/v1/spaces/demo/versions/3/activate")
            {
                return error(code, message);
            }
            None
        });
        for args in [
            &["deploy", "--keep-settings"][..],
            &["rollback", "3", "-s", "demo"],
        ] {
            let mut command = home.signed_in(&mock);
            let ran = run(command.args(args).current_dir(&dir), "").expect(1);
            assert!(
                ran.stderr
                    .starts_with(&format!("error: {code}: {message}\n")),
                "{ran:#?}"
            );
            assert!(
                ran.stderr
                    .contains("  fault: caller (the request needs a change)\n"),
                "{ran:#?}"
            );
            assert!(!ran.stderr.contains("  next:"), "{ran:#?}");
        }
    }
}

/// The definition of a content type that starts another file than the
/// program it brings: the publisher is told who can correct it.
#[test]
fn a_fault_of_a_content_type_names_who_corrects_it() {
    let end = ResultEvent {
        state: DeploymentState::Failed,
        error: Some(
            Error::new(
                ErrorCode::PlanScriptError,
                "the content type `acme` brings the program `dist/hello` and its command starts \
                 something else.",
            )
            .into(),
        ),
    };
    let result = end.clone();
    let mock = deploy_mock(true, end, move |_, _| {
        Reply::Sse(frames(&[DeploymentLogEvent::Result(result.clone())], false))
    });
    let home = Home::new();
    let dir = fastapi_project(&home);
    let ran = run(home.signed_in(&mock).arg("deploy").current_dir(&dir), "").expect(1);
    assert!(
        ran.stderr.contains(
            "  next:  The content type's definition is at fault, not your project: give this \
             message to the server's operator.\n"
        ),
        "{ran:#?}"
    );
}

// ----- the spaces of a galaxy (galaxies, GX2) -----

const ADOPT: &str = "/api/v1/galaxies/analytics/spaces/demo/adopt";
const OFFER: &str = "/api/v1/galaxies/analytics/spaces/demo/offer";
const ACCEPT: &str = "/api/v1/spaces/demo/accept";
const DEMO: &str = "/api/v1/spaces/demo";

/// `demo` as the space of `alice`, or of the galaxy.
fn owned_by(galaxy: Option<&str>) -> Space {
    use openseat_types::galaxies::OwnerKind;
    let mut demo = space(4, Some(2));
    if let Some(galaxy) = galaxy {
        demo.owner = format!("galaxy:{galaxy}");
        demo.owner_kind = OwnerKind::Galaxy;
        demo.galaxy = Some(galaxy.into());
    }
    demo
}

fn the_offer() -> serde_json::Value {
    serde_json::json!({
        "space": "demo", "galaxy": "analytics", "to_user": "alice", "by_user": "go\u{1b}[31mwn",
        "expires_at": "2026-12-31T12:00:00.000Z",
        "secret_count": 2, "attachment_count": 1, "rule_count": 0, "has_source": true,
    })
}

/// Runs `openseat spaces` against the mock.
fn spaces(mock: &Mock, args: &[&str], input: &str) -> common::Ran {
    let home = Home::new();
    run(home.signed_in(mock).arg("spaces").args(args), input)
}

/// A Hub where `demo` belongs to `first` until a request changes it, which
/// is answered by `answer` and then to `then`.
fn moving_mock(
    first: Option<&'static str>,
    change: &'static str,
    then: Option<&'static str>,
    answer: impl Fn() -> Option<Reply> + Send + Sync + 'static,
) -> Mock {
    let moved = AtomicBool::new(false);
    Mock::start(move |r| {
        if r.is("GET", DEMO) {
            let owner = if moved.load(Ordering::SeqCst) {
                then
            } else {
                first
            };
            return json(200, &owned_by(owner));
        }
        if r.is("POST", change) {
            assert_eq!(r.json::<serde_json::Value>(), serde_json::json!({}));
            moved.store(true, Ordering::SeqCst);
            return answer();
        }
        if r.is("GET", "/api/v1/galaxies/analytics") {
            return json(200, &a_galaxy("analytics", "Analytics", 3));
        }
        if r.is("GET", "/api/v1/galaxies/nosuch") {
            return error(ErrorCode::GalaxyNotFound, "There is no galaxy `nosuch`.");
        }
        if r.is("GET", "/api/v1/offers") {
            return json(200, &[the_offer()]);
        }
        None
    })
}

/// What a mock answers to one request.
type Answer = fn() -> Option<Reply>;

fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn a_new_space_is_made_in_the_galaxy_that_deploy_names() {
    let mock = Mock::start(|r| {
        if r.is("POST", "/api/v1/galaxies/analytics/spaces") {
            let body: CreateSpace = r.json();
            assert_eq!(body.name.as_str(), "demo");
            assert_eq!(body.content_type, "fastapi");
            return json(201, &owned_by(Some("analytics")));
        }
        if r.is("POST", "/api/v1/spaces/demo/bundles") {
            return error(ErrorCode::RequestInvalid, "Enough for this test.");
        }
        None
    });
    let home = Home::new();
    let dir = fastapi_project(&home);
    let deploy = |args: &[&str]| {
        let mut command = home.signed_in(&mock);
        run(command.arg("deploy").arg(&dir).args(args), "")
    };
    let ran = deploy(&["--galaxy", "analytics"]).expect(1);
    assert!(
        ran.stdout
            .contains("Created space `demo` in the galaxy `analytics`."),
        "{ran:#?}"
    );
    assert_eq!(mock.calls("POST", "/api/v1/spaces/demo/bundles").len(), 1);
    assert!(mock.calls("POST", "/api/v1/spaces").is_empty());
    // It says where a space is made, so it goes with nothing that makes none.
    let before = mock.requests().len();
    for other in [
        &["--output", "x.tar.gz"][..],
        &["--from-source"],
        &["--follow", "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a62"],
    ] {
        deploy(&[&["--galaxy", "analytics"], other].concat()).expect(2);
    }
    deploy(&["--galaxy", "a--b"]).expect(2);
    assert_eq!(mock.requests().len(), before, "nothing is sent");
}

#[test]
fn deploy_into_a_galaxy_refuses_a_space_elsewhere_before_the_upload() {
    let refused = |mock: &Mock| {
        let home = Home::new();
        let dir = fastapi_project(&home);
        let ran = run(
            home.signed_in(mock)
                .arg("deploy")
                .arg(&dir)
                .args(["--galaxy", "analytics"]),
            "",
        );
        assert!(
            mock.requests().iter().all(|r| !r.path.ends_with("bundles")),
            "nothing is uploaded"
        );
        ran
    };
    // A personal space: the command that moves it is named.
    let mock = Mock::start(|r| {
        r.is("GET", DEMO)
            .then(|| json(200, &owned_by(None)))
            .flatten()
    });
    let ran = refused(&mock).expect(2);
    assert!(
        ran.stderr
            .contains("openseat spaces move demo --to-galaxy analytics"),
        "{ran:#?}"
    );
    assert!(ran.stderr.contains("belongs to `alice`"), "{ran:#?}");
    // Another galaxy's: it comes out by an offer first.
    let mock = Mock::start(|r| {
        r.is("GET", DEMO)
            .then(|| json(200, &owned_by(Some("finance"))))
            .flatten()
    });
    let ran = refused(&mock).expect(2);
    assert!(ran.stderr.contains("`galaxy:finance`"), "{ran:#?}");
    assert!(
        ran.stderr.contains("openseat spaces offer demo"),
        "{ran:#?}"
    );
    assert!(mock.requests().iter().all(|r| r.method == "GET"));

    // The space appears between the question and the creation.
    let appearing = |galaxy: Option<&'static str>| {
        let asked = AtomicUsize::new(0);
        Mock::start(move |r| {
            if r.is("GET", DEMO) {
                if asked.fetch_add(1, Ordering::SeqCst) == 0 {
                    return None;
                }
                return json(200, &owned_by(galaxy));
            }
            if r.is("POST", "/api/v1/galaxies/analytics/spaces") {
                return error(ErrorCode::ConflictNameTaken, "The name is taken.");
            }
            None
        })
    };
    let ran = refused(&appearing(None)).expect(2);
    assert!(ran.stderr.contains("openseat spaces move demo"), "{ran:#?}");
    // One that the caller may not see: what the Hub says, and no more.
    let mock = Mock::start(|r| {
        r.is("POST", "/api/v1/galaxies/analytics/spaces")
            .then(|| error(ErrorCode::ConflictNameTaken, "The name is taken."))
            .flatten()
    });
    let ran = refused(&mock).expect(1);
    assert!(ran.stderr.contains("conflict.name_taken"), "{ran:#?}");
    assert!(!ran.stderr.contains("spaces move"), "{ran:#?}");
    // A Hub without galaxies says so.
    let ran = refused(&Mock::start(|_| None)).expect(1);
    assert!(ran.stderr.contains("this Hub has no galaxies"), "{ran:#?}");
}

#[test]
fn deploy_goes_on_with_a_space_that_is_in_the_galaxy() {
    // From the start, or made there by somebody else just now.
    for first in [0, 1] {
        let asked = AtomicUsize::new(first);
        let mock = Mock::start(move |r| {
            if r.is("GET", DEMO) {
                if asked.fetch_add(1, Ordering::SeqCst) == 1 {
                    return None;
                }
                return json(200, &owned_by(Some("analytics")));
            }
            if r.is("POST", "/api/v1/galaxies/analytics/spaces") {
                return error(ErrorCode::ConflictNameTaken, "The name is taken.");
            }
            if r.is("POST", "/api/v1/spaces/demo/bundles") {
                return error(ErrorCode::RequestInvalid, "Enough for this test.");
            }
            None
        });
        let home = Home::new();
        let dir = fastapi_project(&home);
        let ran = run(
            home.signed_in(&mock)
                .arg("deploy")
                .arg(&dir)
                .args(["--galaxy", "analytics"]),
            "",
        )
        .expect(1);
        assert!(ran.stderr.contains("request.invalid"), "{ran:#?}");
        assert!(!ran.stdout.contains("Created"), "{ran:#?}");
        let made = mock.calls("POST", "/api/v1/galaxies/analytics/spaces");
        assert_eq!(made.len(), first);
    }
}

#[test]
fn a_space_is_moved_into_a_galaxy_only_after_a_yes() {
    let mock = moving_mock(None, ADOPT, Some("analytics"), || {
        json(200, &owned_by(Some("analytics")))
    });
    let move_it = ["move", "demo", "--to-galaxy", "analytics"];
    for input in ["", "n\n"] {
        let ran = spaces(&mock, &move_it, input).expect(2);
        let said = flat(&ran.stderr);
        for part in [
            "The galaxy `analytics` owns it then, not `alice`.",
            "`alice` gets the role `collaborator` in it, which counts only while that account is a \
             member of the galaxy.",
            "The owner's approval ends",
            "agreed that it uses their accounts at a service are asked again",
            "Its notification is suspended",
            "What stays:",
            "Move it? [y/N]",
            "nothing was moved",
            "--yes",
        ] {
            assert!(said.contains(part), "{part}: {ran:#?}");
        }
    }
    assert!(mock.calls("POST", ADOPT).is_empty());
    let ran = spaces(&mock, &move_it, "y\n").expect(0);
    assert!(
        ran.stdout
            .contains("Moved `demo` into the galaxy `analytics`."),
        "{ran:#?}"
    );
    assert_eq!(mock.calls("POST", ADOPT).len(), 1);
    // It is there now: nothing is asked and nothing is sent.
    let ran = spaces(&mock, &move_it, "y\n").expect(2);
    assert!(ran.stderr.contains("already"), "{ran:#?}");
    assert!(!ran.stderr.contains("[y/N]"), "{ran:#?}");

    let mock = moving_mock(None, ADOPT, Some("analytics"), || {
        json(200, &owned_by(Some("analytics")))
    });
    // A galaxy that is not there needs no answer.
    let ran = spaces(&mock, &["move", "demo", "--to-galaxy", "nosuch"], "").expect(1);
    assert!(ran.stderr.contains("galaxy.not_found"), "{ran:#?}");
    assert!(!ran.stderr.contains("[y/N]"), "{ran:#?}");
    let ran = spaces(&mock, &[&move_it[..], &["-y", "--json"]].concat(), "").expect(0);
    assert_eq!(ran.parse::<Space>().galaxy.as_deref(), Some("analytics"));
    // What ends is said all the same.
    assert!(ran.stderr.contains("What stays:"), "{ran:#?}");
    assert!(!ran.stderr.contains("[y/N]"), "{ran:#?}");

    // One of another galaxy comes out by an offer.
    let mock = moving_mock(Some("finance"), ADOPT, None, || None);
    let ran = spaces(&mock, &move_it, "y\n").expect(2);
    assert!(
        ran.stderr.contains("openseat spaces offer demo"),
        "{ran:#?}"
    );
    assert!(mock.calls("POST", ADOPT).is_empty());
}

#[test]
fn an_unclear_answer_to_a_move_does_not_suggest_to_repeat_it() {
    const MOVE: [&str; 5] = ["move", "demo", "--to-galaxy", "analytics", "-y"];
    let there = Some("analytics");
    // The connection is lost, and the space has moved.
    let mock = moving_mock(None, ADOPT, there, || Some(Reply::Cut));
    let ran = spaces(&mock, &MOVE, "").expect(4);
    assert!(
        flat(&ran.stderr)
            .contains("`demo` belongs to `galaxy:analytics` now. Do not move it again"),
        "{ran:#?}"
    );
    // The Hub says itself that it has, with a code whose usual advice is to
    // try again.
    let mock = moving_mock(None, ADOPT, there, || {
        error(
            ErrorCode::ConflictRevision,
            "The space `demo` was moved into the galaxy, and could not be read afterwards.",
        )
    });
    let ran = spaces(&mock, &MOVE, "").expect(1);
    assert!(ran.stderr.contains("Do not move it again"), "{ran:#?}");
    assert!(!ran.stderr.contains("run the command again"), "{ran:#?}");
    let ran = spaces(&mock, &[&MOVE[..], &["--json"]].concat(), "").expect(2);
    assert!(ran.stderr.contains("already"), "{ran:#?}");
    // It has not moved yet, and may still: the Hub ends what it began.
    let answers: [(Answer, i32); 3] = [
        (|| Some(Reply::Cut), 4),
        (|| Some(Reply::Text(502, "bad gateway".into())), 4),
        (
            || error(ErrorCode::DeployInterrupted, "The move stopped."),
            1,
        ),
    ];
    for (answer, code) in answers {
        let mock = moving_mock(None, ADOPT, None, answer);
        let ran = spaces(&mock, &MOVE, "").expect(code);
        let said = flat(&ran.stderr);
        assert!(
            said.contains("It is not known whether `demo` was moved"),
            "{ran:#?}"
        );
        assert!(said.contains("openseat status --space demo"), "{ran:#?}");
        assert_eq!(mock.calls("POST", ADOPT).len(), 1, "it is sent once");
    }
    // A machine reads the same.
    let mock = moving_mock(None, ADOPT, there, || Some(Reply::Cut));
    let ran = spaces(&mock, &[&MOVE[..], &["--json"]].concat(), "").expect(4);
    let error_line = ran.stderr.lines().last().unwrap();
    let shown: serde_json::Value = serde_json::from_str(error_line).unwrap();
    let next = shown["error"]["next"].as_str().unwrap();
    assert!(next.contains("Do not move it again"), "{ran:#?}");
    assert!(shown["error"]["message"].is_string(), "{ran:#?}");
    // A plain refusal is a plain refusal.
    let mock = moving_mock(None, ADOPT, None, || {
        error(ErrorCode::DeployInProgress, "A deployment is under way.")
    });
    let ran = spaces(&mock, &MOVE, "").expect(1);
    assert!(!ran.stderr.contains("not known"), "{ran:#?}");
    assert!(!ran.stderr.contains("openseat deploy --wait"), "{ran:#?}");
}

#[test]
fn a_galaxys_space_is_offered_and_the_offer_withdrawn() {
    use openseat_types::api::galaxies::{Offer, PutOffer};
    let mock = Mock::start(|r| {
        if r.is("GET", DEMO) {
            return json(200, &owned_by(Some("analytics")));
        }
        if r.is("GET", "/api/v1/spaces/mine") {
            return json(200, &owned_by(None));
        }
        if r.is("PUT", OFFER) {
            let body: PutOffer = r.json();
            let mut offer = the_offer();
            offer["to_user"] = body.to_user.clone().into();
            return match body.to_user.as_str() {
                "bob" => json(200, &offer),
                "eve" => Some(Reply::Cut),
                _ => error(ErrorCode::ConflictRevision, "It is offered already."),
            };
        }
        r.is("DELETE", OFFER).then_some(Reply::Empty(204))
    });
    let ran = spaces(&mock, &["offer", "demo", "--to", "bob"], "").expect(0);
    let said = flat(&ran.stdout);
    assert!(said.contains("Offered `demo` to `bob`"), "{ran:#?}");
    assert!(said.contains("2026-12-31T12:00:00"), "{ran:#?}");
    assert!(said.contains("openseat spaces accept demo"), "{ran:#?}");
    assert!(said.contains("openseat spaces withdraw demo"), "{ran:#?}");
    let ran = spaces(&mock, &["offer", "demo", "--to", "bob", "--json"], "").expect(0);
    assert_eq!(ran.parse::<Offer>().to_user, "bob");
    // A second offer: the first is withdrawn, not the command run again.
    let ran = spaces(&mock, &["offer", "demo", "--to", "carol"], "").expect(1);
    assert!(
        ran.stderr.contains("openseat spaces withdraw demo"),
        "{ran:#?}"
    );
    assert!(!ran.stderr.contains("run the command again"), "{ran:#?}");
    let ran = spaces(&mock, &["offer", "demo", "--to", "eve"], "").expect(4);
    assert!(
        flat(&ran.stderr).contains("It is not known whether the offer was made"),
        "{ran:#?}"
    );

    let ran = spaces(&mock, &["withdraw", "demo"], "").expect(0);
    assert!(ran.stdout.contains("withdrawn"), "{ran:#?}");
    let ran = spaces(&mock, &["withdraw", "demo", "--json"], "").expect(0);
    let answer: serde_json::Value = ran.parse();
    assert_eq!(answer, serde_json::json!({"withdrawn": "demo"}));
    assert_eq!(mock.calls("DELETE", OFFER).len(), 2);
    // Only a galaxy's space is offered.
    for args in [&["offer", "mine", "--to", "bob"][..], &["withdraw", "mine"]] {
        let ran = spaces(&mock, args, "").expect(2);
        assert!(ran.stderr.contains("belongs to no galaxy"), "{ran:#?}");
    }
}

#[test]
fn the_offers_to_you_are_listed() {
    let mock = moving_mock(None, ACCEPT, None, || None);
    let ran = spaces(&mock, &["offers"], "").expect(0);
    assert_eq!(
        words_of(&ran.stdout, "SPACE"),
        [
            "SPACE",
            "GALAXY",
            "BY",
            "UNTIL",
            "SECRETS",
            "INTEGRATIONS",
            "RULES",
            "GIT",
            "SOURCE"
        ]
    );
    let line = flat(ran.stdout.lines().nth(1).unwrap());
    assert_eq!(
        line,
        "demo analytics go [31mwn 2026-12-31T12:00:00.000Z 2 1 0 yes"
    );
    let offers: serde_json::Value = spaces(&mock, &["offers", "--json"], "").expect(0).parse();
    assert_eq!(offers, serde_json::json!([the_offer()]));
    // Those of a galaxy, for who gives its spaces away.
    let mock = Mock::start(|r| {
        let theirs = r.is("GET", "/api/v1/galaxies/analytics/offers");
        theirs.then(|| json(200, &[the_offer()])).flatten()
    });
    let ran = spaces(&mock, &["offers", "--galaxy", "analytics"], "").expect(0);
    assert_eq!(
        words_of(&ran.stdout, "SPACE"),
        ["SPACE", "TO", "BY", "UNTIL"]
    );
    let line = flat(ran.stdout.lines().nth(1).unwrap());
    assert!(line.starts_with("demo alice go"), "{line}");
    let ran = spaces(&Mock::start(|_| None), &["offers"], "").expect(1);
    assert!(ran.stderr.contains("this Hub has no galaxies"), "{ran:#?}");
}

fn accepted() -> serde_json::Value {
    serde_json::json!({
        "space": owned_by(None),
        "stays": {
            "secret_count": 2, "secrets": ["API_KEY", "DB_URL"],
            "attachments": [{"integration": "gh", "as": "viewer", "attached_by": "b\u{202e}ob",
                "attached_at": "2026-12-24T12:00:00.000Z"}],
            "has_source": true,
            "source": {"integration": "gh", "repository": "acme/app", "ref": "main", "path": ".",
                "set_by": "bob", "set_at": "2026-12-24T12:00:00.000Z", "follow": true},
            "rules": [{"principal_kind": "group", "principal": "team", "role": "collaborator"}],
        }
    })
}

#[test]
fn an_offer_is_accepted_after_its_counts_and_a_yes() {
    let mock = moving_mock(Some("analytics"), ACCEPT, None, || json(200, &accepted()));
    let ran = spaces(&mock, &["accept", "demo"], "").expect(2);
    let said = flat(&ran.stderr);
    for part in [
        "`go [31mwn` offers you the space `demo` of the galaxy `analytics`",
        "2 secrets, 1 integration, 0 access rules and a Git source",
        "You own it then",
        "Accept it? [y/N]",
        "nothing was accepted",
        "--yes",
    ] {
        assert!(said.contains(part), "{part}: {ran:#?}");
    }
    assert!(!ran.all().contains('\u{1b}'), "{ran:#?}");
    assert!(mock.calls("POST", ACCEPT).is_empty());
    let ran = spaces(&mock, &["accept", "demo"], "y\n").expect(0);
    let said = flat(&ran.stdout);
    for part in [
        "You own `demo` now.",
        "API_KEY, DB_URL",
        "gh (viewer), attached by `b ob`",
        "`acme/app` at `main`",
        "followed with the account of `bob`",
        "group team collaborator",
    ] {
        assert!(said.contains(part), "{part}: {ran:#?}");
    }
    let ran = spaces(&mock, &["accept", "demo", "--yes", "--json"], "").expect(0);
    let answer: serde_json::Value = ran.parse();
    assert_eq!(answer["stays"]["secrets"][0], "API_KEY");
    assert!(ran.stderr.contains("2 secrets"), "{ran:#?}");
    assert_eq!(mock.calls("POST", ACCEPT).len(), 2);

    // What could not be read is not told as nothing.
    let mock = moving_mock(Some("analytics"), ACCEPT, None, || {
        json(200, &serde_json::json!({"stays": {"rules": []}}))
    });
    let ran = spaces(&mock, &["accept", "demo", "-y"], "").expect(0);
    assert!(
        words_of(&ran.stdout, "secrets:")
            .join(" ")
            .contains("not shown"),
        "{ran:#?}"
    );
    assert!(ran.stdout.contains("You own `demo` now."), "{ran:#?}");

    // No offer: nothing is asked and nothing is sent.
    let ran = spaces(&mock, &["accept", "other", "-y"], "").expect(1);
    assert!(ran.stderr.contains("offer.not_found"), "{ran:#?}");
    assert!(ran.stderr.contains("openseat spaces offers"), "{ran:#?}");
    assert!(mock.calls("POST", "/api/v1/spaces/other/accept").is_empty());
}

#[test]
fn an_unclear_answer_to_accepting_is_looked_up() {
    let mock = moving_mock(Some("analytics"), ACCEPT, None, || Some(Reply::Cut));
    let ran = spaces(&mock, &["accept", "demo", "-y"], "").expect(4);
    let said = flat(&ran.stderr);
    assert!(
        said.contains("`demo` belongs to `alice` now. Do not accept it again"),
        "{ran:#?}"
    );
    // It came with things that were not shown.
    assert!(
        said.contains("openseat access show --space demo"),
        "{ran:#?}"
    );
    let mock = moving_mock(Some("analytics"), ACCEPT, Some("analytics"), || {
        Some(Reply::Cut)
    });
    let ran = spaces(&mock, &["accept", "demo", "-y"], "").expect(4);
    assert!(
        flat(&ran.stderr).contains("It is not known whether"),
        "{ran:#?}"
    );
    // The space of a galaxy is not open to the account it is offered to: a
    // refusal is clear, and a lost answer is not.
    for (answer, code, known) in [
        ((|| Some(Reply::Cut)) as Answer, 4, false),
        (
            || error(ErrorCode::OfferNotFound, "There is no offer."),
            1,
            true,
        ),
        (
            || error(ErrorCode::DeployInProgress, "A deployment is under way."),
            1,
            true,
        ),
    ] {
        let mock = Mock::start(move |r| {
            if r.is("GET", "/api/v1/offers") {
                return json(200, &[the_offer()]);
            }
            r.is("POST", ACCEPT).then(answer).flatten()
        });
        let ran = spaces(&mock, &["accept", "demo", "-y"], "").expect(code);
        assert_eq!(!ran.stderr.contains("not known"), known, "{ran:#?}");
        assert!(!ran.stderr.contains("openseat deploy --wait"), "{ran:#?}");
    }
}

#[test]
fn an_offer_is_declined() {
    let mock = Mock::start(|r| {
        r.is("POST", "/api/v1/spaces/demo/decline").then(|| {
            assert_eq!(r.body, b"{}");
            Reply::Empty(204)
        })
    });
    let ran = spaces(&mock, &["decline", "demo"], "").expect(0);
    assert!(ran.stdout.contains("Declined"), "{ran:#?}");
    let ran = spaces(&mock, &["decline", "demo", "--json"], "").expect(0);
    let answer: serde_json::Value = ran.parse();
    assert_eq!(answer, serde_json::json!({"declined": "demo"}));
}

#[test]
fn the_bounds_of_a_galaxy_are_set_at_the_revision_read() {
    use openseat_types::api::galaxies::PutBounds;
    const BOUNDS: &str = "/api/v1/galaxies/analytics/bounds";
    let mock = Mock::start(|r| {
        if r.is("GET", "/api/v1/galaxies/analytics") {
            return json(200, &a_galaxy("analytics", "Analytics", 3));
        }
        r.is("PUT", BOUNDS)
            .then(|| {
                let body: PutBounds = r.json();
                let mut galaxy = a_galaxy("analytics", "Analytics", 4);
                galaxy["bounds"]["volume_quota"] = body.volume_quota.unwrap_or(0).into();
                json(200, &galaxy)
            })
            .flatten()
    });
    let bounds = |args: &[&str]| {
        let home = Home::new();
        let mut command = home.signed_in(&mock);
        command.args(["admin", "galaxies", "bounds", "analytics"]);
        run(command.args(args), "")
    };
    let ran = bounds(&["--volume-quota", "50GiB"]).expect(0);
    assert!(
        ran.stdout
            .contains("storage:     50.0 GiB of at most 50.0 GiB"),
        "{ran:#?}"
    );
    let ran = bounds(&["--max-spaces", "200", "--max-volumes", "0", "--json"]).expect(0);
    assert_eq!(ran.parse::<Galaxy>().revision, 4);
    let sent = mock.calls("PUT", BOUNDS);
    assert_eq!(sent[0].header("if-match"), Some("3"));
    let bodies: Vec<serde_json::Value> = sent.iter().map(Recorded::json).collect();
    assert_eq!(
        bodies,
        [
            serde_json::json!({"volume_quota": 53_687_091_200_u64}),
            serde_json::json!({"max_spaces": 200, "max_volumes": 0}),
        ]
    );
    let before = mock.requests().len();
    let ran = bounds(&["--volume-quota", "50GB"]).expect(2);
    assert!(ran.stderr.contains("is not a size"), "{ran:#?}");
    bounds(&[]).expect(2);
    bounds(&["--max-spaces", "-1"]).expect(2);
    assert_eq!(mock.requests().len(), before, "nothing is sent");
}

#[test]
fn rules_bound_to_the_galaxy_are_shown_apart_and_ended_by_name() {
    use openseat_types::api::PrincipalKind;
    use openseat_types::api::access::{Access, AccessRule, PrincipalRef, PutAccess};
    let rule = |kind, name: &str| AccessRule {
        principal_kind: kind,
        principal: name.into(),
        role: "collaborator".into(),
    };
    let (user, group) = (PrincipalKind::User, PrincipalKind::Group);
    let mock = Mock::start(move |r| {
        let mut access = Access {
            visibility: Visibility::Private,
            rules: vec![rule(group, "gpub")],
            galaxy_bound: vec![rule(user, "gpub"), rule(user, "bob")],
            every_space_roles: Vec::new(),
            sources: Vec::new(),
            revision: 4,
        };
        if r.is("PUT", "/api/v1/spaces/demo/access") {
            let body: PutAccess = r.json();
            access.rules = body.rules;
            for ended in body.end_bound {
                access.galaxy_bound.retain(|b| {
                    (b.principal_kind, &b.principal) != (ended.principal_kind, &ended.principal)
                });
            }
        } else if !r.is("GET", "/api/v1/spaces/demo/access") {
            return None;
        }
        json(200, &access)
    });
    let access = |args: &[&str]| {
        let home = Home::new();
        let mut command = home.signed_in(&mock);
        run(command.arg("access").args(args).args(["-s", "demo"]), "")
    };
    let ran = access(&["show"]).expect(0);
    let (own, bound) = ran.stdout.split_once("Bound to the galaxy").unwrap();
    assert_eq!(words_of(own, "group"), ["group", "gpub", "collaborator"]);
    assert!(!own.contains("bob"), "{ran:#?}");
    assert!(
        flat(bound).contains("user gpub collaborator user bob collaborator"),
        "{ran:#?}"
    );

    let sent = || -> PutAccess {
        let all = mock.calls("PUT", "/api/v1/spaces/demo/access");
        all.last().unwrap().json()
    };
    let ran = access(&["revoke", "--user", "gpub"]).expect(0);
    let ended = PrincipalRef {
        principal_kind: user,
        principal: "gpub".into(),
    };
    // The group of the same name keeps its rule, and `bob` his.
    assert_eq!(sent().end_bound, [ended]);
    assert_eq!(sent().rules, [rule(group, "gpub")]);
    assert_eq!(
        words_of(&ran.stdout, "user"),
        ["user", "bob", "collaborator"]
    );
    access(&["revoke", "--group", "gpub"]).expect(0);
    assert!(sent().rules.is_empty() && sent().end_bound.is_empty());
    access(&["revoke", "--group", "bob"]).expect(2);
    // Nothing else ends a bound rule in passing.
    access(&["visibility", "all_users"]).expect(0);
    assert!(sent().end_bound.is_empty());
}

// ----- the volumes of a galaxy (galaxies, GX3) -----

const VOLUMES: &str = "/api/v1/galaxies/analytics/volumes";
const SHARED: &str = "/api/v1/galaxies/analytics/volumes/shared";
const RESTORE: &str = "/api/v1/galaxies/analytics/volumes/shared/restore";
const MOUNTED: &str = "/api/v1/galaxies/analytics/volumes/shared/mounts/demo";

/// The volume `shared`, 1 GiB of 50 used, that `ingest` mounts to write.
fn a_volume(state: &str) -> serde_json::Value {
    serde_json::json!({
        "id": "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a62", "name": "shared", "kind": "systemd",
        "backend": null, "quota": 53_687_091_200_u64, "method": "hard",
        "used": 1_073_741_824, "measured_at": "2026-12-24T12:00:00.000Z", "state": state,
        "shared_writers": false, "unshared_files": 0, "revision": 2,
        "mounts": [{"space": "ingest", "path": "/mnt/shared", "read_only": false}],
    })
}

/// The volume with other values in some fields.
fn volume_with(state: &str, fields: serde_json::Value) -> serde_json::Value {
    let mut volume = a_volume(state);
    for (key, value) in fields.as_object().unwrap() {
        volume[key] = value.clone();
    }
    volume
}

fn unmounted(state: &str) -> serde_json::Value {
    volume_with(state, serde_json::json!({"mounts": []}))
}

fn no_volume() -> Option<Reply> {
    error(ErrorCode::VolumeNotFound, "There is no volume `shared`.")
}

/// Runs `openseat galaxy volume` against the mock.
fn volume(mock: &Mock, args: &[&str], input: &str) -> common::Ran {
    let home = Home::new();
    run(
        home.signed_in(mock).args(["galaxy", "volume"]).args(args),
        input,
    )
}

/// A Hub that answers the change of a volume with `answer`. The volume is
/// `before` until then; each later reading is the next of `after`, and the
/// last of them stays. `None` is a volume that is not there.
fn volume_mock(
    before: Option<serde_json::Value>,
    after: Vec<Option<serde_json::Value>>,
    answer: impl Fn(&Recorded) -> Option<Reply> + Send + Sync + 'static,
) -> Mock {
    let changed = AtomicBool::new(false);
    let reads = AtomicUsize::new(0);
    Mock::start(move |r| {
        if r.is("GET", SHARED) {
            let now = if changed.load(Ordering::SeqCst) {
                let at = reads.fetch_add(1, Ordering::SeqCst);
                &after[at.min(after.len() - 1)]
            } else {
                &before
            };
            return match now {
                Some(volume) => json(200, volume),
                None => no_volume(),
            };
        }
        if r.path.starts_with(VOLUMES) && r.method != "GET" {
            changed.store(true, Ordering::SeqCst);
            return answer(r);
        }
        if r.path.starts_with("/api/v1/changes/") {
            return answer(r);
        }
        None
    })
}

#[test]
fn the_volumes_of_a_galaxy_are_listed() {
    let mock = Mock::start(|r| {
        r.is("GET", VOLUMES)
            .then(|| {
                let over = volume_with(
                    "over_quota",
                    serde_json::json!({
                        "name": "models", "kind": "podman", "backend": "main",
                        "method": "measured", "used": 64_424_509_440_u64, "mounts": [],
                    }),
                );
                let new = volume_with(
                    "creating",
                    serde_json::json!({
                        "name": "new", "used": null, "measured_at": null, "mounts": [],
                    }),
                );
                json(200, &[over, new, a_volume("ready")])
            })
            .flatten()
    });
    let ran = volume(&mock, &["list", "analytics"], "").expect(0);
    let line = |first: &str| words_of(&ran.stdout, first).join(" ");
    assert_eq!(line("NAME"), "NAME KIND QUOTA USED STATE MOUNTS");
    // A quota that stops no write is not shown as one that does.
    assert_eq!(
        line("models"),
        "models podman (main) 50.0 GiB, not enforced 60.0 GiB OVER QUOTA 0"
    );
    assert_eq!(line("new"), "new systemd 50.0 GiB - creating 0");
    assert_eq!(line("shared"), "shared systemd 50.0 GiB 1.0 GiB ready 1");
    let shown: serde_json::Value = volume(&mock, &["list", "analytics", "--json"], "")
        .expect(0)
        .parse();
    assert_eq!(shown[0]["method"], "measured");
    assert_eq!(shown[0]["quota"], 53_687_091_200_u64);
}

#[test]
fn a_volume_is_shown_with_its_quota_its_use_and_its_mounts() {
    let show = |volume_now: serde_json::Value| {
        let mock = volume_mock(Some(volume_now), vec![None], |_| None);
        volume(&mock, &["show", "analytics", "shared"], "").expect(0)
    };
    let ran = show(a_volume("ready"));
    for line in [
        "volume:   shared",
        "galaxy:   analytics",
        "kind:     systemd",
        "state:    ready",
        "quota:    50.0 GiB, enforced: a write above it fails",
        "used:     1.0 GiB, measured 2026-12-24T12:00:00.000Z",
        "writers:  one space at a time",
        "unshared: 0 files that other spaces cannot use",
        "revision: 2",
    ] {
        assert!(ran.stdout.lines().any(|l| l == line), "{line}: {ran:#?}");
    }
    assert_eq!(
        words_of(&ran.stdout, "ingest").join(" "),
        "ingest /mnt/shared read and write"
    );
    let ran = show(volume_with(
        "over_quota",
        serde_json::json!({
            "kind": "podman", "backend": "main", "method": "measured",
            "used": 64_424_509_440_u64, "shared_writers": true, "unshared_files": 3,
            "mounts": [{"space": "board", "path": "/mnt/x", "read_only": true}],
        }),
    ));
    for part in [
        "kind:     podman, backend `main`",
        "state:    OVER QUOTA",
        "quota:    50.0 GiB, NOT enforced: the use is only measured, and a write above it is not \
         stopped",
        "writers:  several spaces at once",
        "unshared: 3 files",
    ] {
        assert!(ran.stdout.contains(part), "{part}: {ran:#?}");
    }
    assert_eq!(
        words_of(&ran.stdout, "board").join(" "),
        "board /mnt/x read-only"
    );
    // Nothing measured is not told as nothing used, and what a newer Hub
    // says is not told as something else.
    let ran = show(volume_with(
        "frozen",
        serde_json::json!({
            "method": "soft", "used": null, "measured_at": null, "unshared_files": null,
            "mounts": [],
        }),
    ));
    for part in [
        "used:     not measured yet",
        "unshared: not measured yet",
        "state:    unknown",
        "how it is kept is not known",
        "mounts:   none",
    ] {
        assert!(ran.stdout.contains(part), "{part}: {ran:#?}");
    }
    // Over its quota, because it could not be measured.
    let ran = show(volume_with(
        "over_quota",
        serde_json::json!({"method": "measured", "used": null}),
    ));
    assert!(
        ran.stdout.contains("used:     could not be measured"),
        "{ran:#?}"
    );
    // More than its quota and deleted: both are said.
    let ran = show(volume_with(
        "deleting",
        serde_json::json!({"method": "measured", "used": 64_424_509_440_u64}),
    ));
    assert!(ran.stdout.contains("deleting, OVER QUOTA"), "{ran:#?}");
}

#[test]
fn a_volume_is_measured_only_when_asked() {
    let mock = volume_mock(Some(a_volume("ready")), vec![None], |_| None);
    let ran = volume(&mock, &["show", "analytics", "shared", "--json"], "").expect(0);
    assert!(!ran.stderr.contains("Measuring"), "{ran:#?}");
    let ran = volume(
        &mock,
        &["show", "analytics", "shared", "--measure", "--json"],
        "",
    )
    .expect(0);
    assert!(ran.stderr.contains("Measuring `shared`"), "{ran:#?}");
    let shown: openseat_types::api::galaxies::Volume = ran.parse();
    assert_eq!(shown.used, Some(1_073_741_824));
    let sent: Vec<_> = mock
        .calls("GET", SHARED)
        .into_iter()
        .map(|r| r.query)
        .collect();
    assert_eq!(sent, ["", "measure=true"]);

    let mock = Mock::start(|r| r.is("GET", SHARED).then_some(Reply::Cut));
    let ran = volume(&mock, &["show", "analytics", "shared", "--measure"], "").expect(4);
    assert!(
        flat(&ran.stderr).contains("Without `--measure` the command shows the last measurement"),
        "{ran:#?}"
    );
}

const CREATE: [&str; 7] = [
    "create",
    "analytics",
    "shared",
    "--size",
    "50GiB",
    "--kind",
    "systemd",
];

#[test]
fn a_volume_is_created_and_waited_for() {
    use openseat_types::api::galaxies::CreateVolume;
    let creating = || Some(unmounted("creating"));
    let mock = volume_mock(
        None,
        vec![creating(), creating(), Some(unmounted("ready"))],
        |_| json(201, &unmounted("creating")),
    );
    let ran = volume(&mock, &CREATE, "").expect(0);
    assert!(
        ran.stdout
            .contains("Waiting until the storage of `shared` is made..."),
        "{ran:#?}"
    );
    assert!(
        ran.stdout.contains("Created the volume `shared`."),
        "{ran:#?}"
    );
    assert!(ran.stdout.contains("state:    ready"), "{ran:#?}");
    assert_eq!(mock.calls("GET", SHARED).len(), 3);
    let sent = mock.calls("POST", VOLUMES);
    assert_eq!(sent.len(), 1);
    let body: CreateVolume = sent[0].json();
    assert_eq!(body.quota, 53_687_091_200);
    assert_eq!(body.kind.as_str(), "systemd");
    assert!(!body.shared_writers && body.backend.is_none());

    // One that is ready at once is not asked for again. A warning of the
    // Hub goes to standard error.
    let mock = volume_mock(None, vec![None], |_| {
        json(
            201,
            &volume_with(
                "ready",
                serde_json::json!({
                    "kind": "podman", "backend": "main", "shared_writers": true, "mounts": [],
                    "warnings": ["SQLite needs one\u{1b}[31m writer."],
                }),
            ),
        )
    });
    let ran = volume(
        &mock,
        &[
            "create",
            "analytics",
            "shared",
            "--size=1024B",
            "--kind=podman",
            "--backend=main",
            "--shared-writers=on",
            "--json",
        ],
        "",
    )
    .expect(0);
    assert!(
        ran.stderr
            .contains("warning: SQLite needs one [31m writer."),
        "{ran:#?}"
    );
    let made: openseat_types::api::galaxies::Volume = ran.parse();
    assert_eq!(made.backend.as_deref(), Some("main"));
    assert!(mock.calls("GET", SHARED).is_empty());
    let body: serde_json::Value = mock.calls("POST", VOLUMES)[0].json();
    assert_eq!(
        body,
        serde_json::json!({
            "name": "shared", "kind": "podman", "backend": "main", "quota": 1024,
            "shared_writers": true,
        })
    );

    // Without waiting it ends with the state there is.
    let mock = volume_mock(None, vec![creating()], |_| {
        json(201, &unmounted("creating"))
    });
    let ran = volume(&mock, &[&CREATE[..], &["--no-wait"]].concat(), "").expect(0);
    assert!(ran.stdout.contains("being made"), "{ran:#?}");
    assert!(!ran.stdout.contains("Created"), "{ran:#?}");
    assert!(mock.calls("GET", SHARED).is_empty());
}

#[test]
fn a_volume_that_could_not_be_made_fails_the_command() {
    // The row is gone, is being removed, or is that of another volume.
    let mut other = unmounted("ready");
    other["id"] = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a63".into();
    for after in [None, Some(unmounted("removing")), Some(other)] {
        let mock = volume_mock(None, vec![Some(unmounted("creating")), after], |_| {
            json(201, &unmounted("creating"))
        });
        let ran = volume(&mock, &CREATE, "").expect(1);
        assert!(
            ran.stderr.contains("The volume `shared` could not be made"),
            "{ran:#?}"
        );
        assert!(ran.stderr.contains("volume.create_failed"), "{ran:#?}");
        assert!(!ran.stdout.contains("Created"), "{ran:#?}");
    }
    // A refusal is shown as it is.
    let mock = volume_mock(None, vec![None], |_| {
        error(ErrorCode::VolumeNoRoom, "The quotas would be too large.")
    });
    let ran = volume(&mock, &CREATE, "").expect(1);
    assert!(ran.stderr.contains("volume.no_room"), "{ran:#?}");
    assert!(!ran.stderr.contains("not known"), "{ran:#?}");
    assert!(mock.calls("GET", SHARED).is_empty());
    // The Hub is lost while the volume is made.
    let polls = AtomicUsize::new(0);
    let mock = Mock::start(move |r| {
        if r.is("POST", VOLUMES) {
            return json(201, &unmounted("creating"));
        }
        polls.fetch_add(1, Ordering::SeqCst);
        r.is("GET", SHARED).then_some(Reply::Cut)
    });
    let ran = volume(&mock, &CREATE, "").expect(4);
    assert!(
        flat(&ran.stderr).contains(
            "The Hub goes on making the volume. `openseat galaxy volume show analytics shared` \
             shows its state"
        ),
        "{ran:#?}"
    );
}

#[test]
fn an_unclear_answer_to_creating_a_volume_is_looked_up_and_not_repeated() {
    for (now, said) in [
        (
            Some(unmounted("creating")),
            "There is a volume `shared` now, in the state `creating`. Do not create it again",
        ),
        (
            None,
            "It is not known whether the volume `shared` was created. A moment later it was not \
             there",
        ),
    ] {
        let mock = volume_mock(None, vec![now], |_| Some(Reply::Cut));
        let ran = volume(&mock, &CREATE, "").expect(4);
        assert!(flat(&ran.stderr).contains(said), "{said}: {ran:#?}");
        assert!(
            ran.stderr
                .contains("openseat galaxy volume show analytics shared"),
            "{ran:#?}"
        );
        assert_eq!(mock.calls("POST", VOLUMES).len(), 1, "it is sent once");
    }
    // Nothing answers any more.
    let mock = Mock::start(|r| r.path.starts_with(VOLUMES).then_some(Reply::Cut));
    let ran = volume(&mock, &CREATE, "").expect(4);
    assert!(
        flat(&ran.stderr).contains("It is not known whether the volume `shared` was created."),
        "{ran:#?}"
    );
}

#[test]
fn a_size_that_is_none_costs_no_request() {
    let mock = Mock::start(|_| None);
    let sizes = [
        "",
        "x",
        "50",
        "50GB",
        "-1GiB",
        "1.5GiB",
        "0B",
        "0GiB",
        "16777216TiB",
        "18446744073709551616B",
    ];
    for size in sizes {
        let size = format!("--size={size}");
        for args in [
            &["create", "analytics", "shared", "--kind=systemd", &size][..],
            &["resize", "analytics", "shared", &size][..],
        ] {
            let ran = volume(&mock, args, "").expect(2);
            assert!(ran.stderr.contains("--size"), "{size}: {ran:#?}");
        }
    }
    let ran = volume(&mock, &["resize", "analytics", "shared", "--size=0B"], "").expect(2);
    assert!(ran.stderr.contains("more than nothing"), "{ran:#?}");
    // What else is a mistake of the command.
    for args in [
        &["resize", "analytics", "shared"][..],
        &["create", "analytics", "shared", "--size=1GiB"][..],
        &["create", "analytics", "shared", "--kind=systemd"][..],
        &[
            "create",
            "analytics",
            "shared",
            "--size=1GiB",
            "--kind=docker",
        ][..],
        &[
            "create",
            "analytics",
            "a_b",
            "--size=1GiB",
            "--kind=systemd",
        ][..],
    ] {
        volume(&mock, args, "").expect(2);
    }
    assert!(mock.requests().is_empty(), "nothing is sent");
}

#[test]
fn a_volume_is_resized_at_the_revision_read() {
    use openseat_types::api::galaxies::UpdateVolume;
    let mock = volume_mock(
        Some(a_volume("ready")),
        vec![Some(a_volume("ready"))],
        |r| {
            let body: UpdateVolume = r.json();
            let mut now = volume_with(
                "over_quota",
                serde_json::json!({"method": "measured", "used": 64_424_509_440_u64, "revision": 3}),
            );
            if let Some(quota) = body.quota {
                now["quota"] = quota.into();
            }
            if body.shared_writers == Some(true) {
                now["shared_writers"] = true.into();
                now["warnings"] = serde_json::json!(["Several programs may write at once."]);
            }
            json(200, &now)
        },
    );
    let ran = volume(
        &mock,
        &["resize", "analytics", "shared", "--size", "20GiB"],
        "",
    )
    .expect(0);
    assert!(
        ran.stdout.contains("Changing the volume `shared`..."),
        "{ran:#?}"
    );
    assert!(ran.stdout.contains("quota:    20.0 GiB"), "{ran:#?}");
    assert!(ran.stdout.contains("state:    OVER QUOTA"), "{ran:#?}");
    let ran = volume(
        &mock,
        &["resize", "analytics", "shared", "--shared-writers", "on"],
        "",
    )
    .expect(0);
    assert!(
        ran.stderr
            .contains("warning: Several programs may write at once."),
        "{ran:#?}"
    );
    let sent = mock.calls("PATCH", SHARED);
    assert_eq!(sent[0].header("if-match"), Some("2"));
    let bodies: Vec<serde_json::Value> = sent.iter().map(Recorded::json).collect();
    assert_eq!(
        bodies,
        [
            serde_json::json!({"quota": 21_474_836_480_u64}),
            serde_json::json!({"shared_writers": true}),
        ]
    );

    // A change meanwhile: once more, and not again.
    let mock = volume_mock(
        Some(a_volume("ready")),
        vec![Some(a_volume("ready"))],
        |_| error(ErrorCode::ConflictRevision, "It was changed meanwhile."),
    );
    let resize = ["resize", "analytics", "shared", "--size", "20GiB"];
    let ran = volume(&mock, &resize, "").expect(1);
    assert!(ran.stderr.contains("conflict.revision"), "{ran:#?}");
    assert_eq!(mock.calls("PATCH", SHARED).len(), 2);

    // A lost answer is looked up, and the change is not sent again.
    for (quota, said) in [
        (
            21_474_836_480_u64,
            "The volume `shared` has what you asked for now",
        ),
        (
            53_687_091_200,
            "It is not known whether the volume `shared` was changed. A moment later its quota \
             was 50.0 GiB and it let one space at a time write",
        ),
    ] {
        let now = volume_with("ready", serde_json::json!({ "quota": quota }));
        let mock = volume_mock(Some(a_volume("ready")), vec![Some(now)], |_| {
            Some(Reply::Cut)
        });
        let ran = volume(&mock, &resize, "").expect(4);
        assert!(flat(&ran.stderr).contains(said), "{said}: {ran:#?}");
        assert_eq!(mock.calls("PATCH", SHARED).len(), 1);
    }
}

#[test]
fn a_volume_is_deleted_only_after_a_yes_and_restored() {
    let deleting = || Some(unmounted("deleting"));
    let answer = |r: &Recorded| match r.method.as_str() {
        "DELETE" => json(200, &unmounted("deleting")),
        _ => json(200, &unmounted("ready")),
    };
    let mock = volume_mock(Some(unmounted("ready")), vec![deleting()], answer);
    let delete = ["delete", "analytics", "shared"];
    for input in ["", "n\n"] {
        let ran = volume(&mock, &delete, input).expect(2);
        let said = flat(&ran.stderr);
        for part in [
            "This deletes the volume `shared` of the galaxy `analytics`, with 1.0 GiB in it",
            "No space mounts it.",
            "It can be restored for 24 hours, or for as long as the operator has set in \
             `galaxies.volume_hold`",
            "`openseat galaxy volume restore analytics shared`",
            "`server.galaxies.manage`",
            "Then what is in it is removed for good.",
            "Delete it? [y/N]",
            "nothing was deleted",
            "--yes",
        ] {
            assert!(said.contains(part), "{part}: {ran:#?}");
        }
    }
    assert!(mock.calls("DELETE", SHARED).is_empty());
    let ran = volume(&mock, &delete, "y\n").expect(0);
    assert!(
        flat(&ran.stdout).contains(
            "Deleted the volume `shared`. `openseat galaxy volume restore analytics shared` \
             brings it back until its data is removed."
        ),
        "{ran:#?}"
    );
    // A Hub that says until when is believed.
    const UNTIL: &str = "2026-12-29T12:00:00.000Z";
    let held = |state: &str| {
        volume_with(
            state,
            serde_json::json!({"mounts": [], "delete_after": UNTIL}),
        )
    };
    let dated = volume_mock(
        Some(unmounted("ready")),
        vec![Some(held("deleting"))],
        move |_| json(200, &held("deleting")),
    );
    let ran = volume(&dated, &delete, "y\n").expect(0);
    assert!(
        ran.stdout
            .contains(&format!("brings it back until {UNTIL}.")),
        "{ran:#?}"
    );
    let ran = volume(&dated, &["show", "analytics", "shared"], "").expect(0);
    assert!(
        ran.stdout.contains(&format!("restore:  until {UNTIL}")),
        "{ran:#?}"
    );
    let sent = mock.calls("DELETE", SHARED);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].header("if-match"), Some("2"));
    // It is deleted already: nothing is asked and nothing is sent.
    let ran = volume(&mock, &delete, "y\n").expect(2);
    assert!(ran.stderr.contains("already"), "{ran:#?}");
    assert!(!ran.stderr.contains("[y/N]"), "{ran:#?}");
    assert_eq!(mock.calls("DELETE", SHARED).len(), 1);

    let ran = volume(&mock, &["restore", "analytics", "shared"], "").expect(0);
    assert!(
        ran.stdout.contains("Restored the volume `shared`."),
        "{ran:#?}"
    );
    assert!(ran.stdout.contains("state:    ready"), "{ran:#?}");
    let sent = mock.calls("POST", RESTORE);
    assert_eq!(
        sent[0].json::<serde_json::Value>(),
        serde_json::json!({}),
        "an empty body"
    );

    // Without a question, what happens is said all the same.
    let mock = volume_mock(Some(unmounted("ready")), vec![deleting()], answer);
    let ran = volume(&mock, &[&delete[..], &["-y", "--json"]].concat(), "").expect(0);
    let shown: serde_json::Value = ran.parse();
    assert_eq!(shown["state"], "deleting");
    assert!(ran.stderr.contains("galaxies.volume_hold"), "{ran:#?}");
    assert!(!ran.stderr.contains("[y/N]"), "{ran:#?}");
}

#[test]
fn a_mounted_volume_is_not_deleted_and_its_spaces_are_named() {
    let mock = volume_mock(Some(a_volume("ready")), vec![None], |_| None);
    let ran = volume(&mock, &["delete", "analytics", "shared", "-y"], "").expect(2);
    for part in [
        "`ingest`",
        "openseat galaxy volume unmount analytics shared <SPACE>",
        "nothing was deleted",
    ] {
        assert!(flat(&ran.stderr).contains(part), "{part}: {ran:#?}");
    }
    assert!(mock.calls("DELETE", SHARED).is_empty());
    // One mounted after it was read is refused by the Hub.
    let mock = volume_mock(
        Some(unmounted("ready")),
        vec![Some(a_volume("ready"))],
        |_| error(ErrorCode::VolumeInUse, "The space `ingest` mounts it."),
    );
    let ran = volume(&mock, &["delete", "analytics", "shared", "-y"], "").expect(1);
    assert!(ran.stderr.contains("volume.in_use"), "{ran:#?}");
    assert!(
        ran.stderr.contains("openseat galaxy volume unmount"),
        "{ran:#?}"
    );
}

#[test]
fn an_unclear_answer_to_deleting_or_restoring_a_volume_is_looked_up() {
    let deleting = || Some(unmounted("deleting"));
    let ready = || Some(unmounted("ready"));
    let delete = ["delete", "analytics", "shared", "-y"];
    let restore = ["restore", "analytics", "shared"];
    for (args, before, after, said) in [
        (
            &delete[..],
            ready(),
            deleting(),
            "The volume `shared` is deleted now, and can still be restored",
        ),
        (
            &delete[..],
            ready(),
            None,
            "The volume `shared` is gone now",
        ),
        (
            &delete[..],
            ready(),
            ready(),
            "It is not known whether the volume `shared` was deleted. A moment later its state \
             was `ready`",
        ),
        (
            &restore[..],
            deleting(),
            ready(),
            "The volume `shared` is restored",
        ),
        (
            &restore[..],
            deleting(),
            deleting(),
            "It is not known whether the volume `shared` was restored. A moment later its state \
             was `deleting`",
        ),
    ] {
        let mock = volume_mock(before, vec![after], |_| Some(Reply::Cut));
        let ran = volume(&mock, args, "").expect(4);
        assert!(flat(&ran.stderr).contains(said), "{said}: {ran:#?}");
    }
}

/// `shared` as `demo` mounts it too.
fn mounted_in_demo(path: &str, read_only: bool) -> serde_json::Value {
    volume_with(
        "ready",
        serde_json::json!({"mounts": [
            {"space": "demo", "path": path, "read_only": read_only},
            {"space": "ingest", "path": "/mnt/shared", "read_only": false},
        ]}),
    )
}

#[test]
fn a_volume_is_mounted_and_the_change_is_followed() {
    use openseat_types::api::galaxies::PutMount;
    let id = ChangeId::new();
    let polls = AtomicUsize::new(0);
    let mock = volume_mock(
        Some(a_volume("ready")),
        vec![Some(mounted_in_demo("/mnt/shared", true))],
        move |r| {
            if r.is("GET", &format!("/api/v1/changes/{id}")) {
                let state = match polls.fetch_add(1, Ordering::SeqCst) {
                    0 => ChangeState::Starting,
                    _ => ChangeState::Succeeded,
                };
                return json(200, &change(id, ChangeKind::Settings, state));
            }
            assert!(r.is("PUT", MOUNTED), "{r:?}");
            let mut begun = change(id, ChangeKind::Settings, ChangeState::Queued);
            begun.note = Some("Several\u{1b}[31m may write.".into());
            json(202, &begun)
        },
    );
    let mount = ["mount", "analytics", "shared", "demo", "--read-only"];
    let ran = volume(&mock, &mount, "").expect(0);
    assert!(
        flat(&ran.stderr).contains(
            "This mounts the volume `shared` in the space `demo` at `/mnt/shared`, read-only. The \
             instances of `demo` are replaced; a run that is going keeps the mounts it has."
        ),
        "{ran:#?}"
    );
    assert!(
        ran.stderr.contains("warning: Several [31m may write."),
        "{ran:#?}"
    );
    assert!(
        flat(&ran.stdout).contains(
            "Mounted `shared` in `demo` at `/mnt/shared`, read-only; the instances were replaced. \
             Its programs find the directory in `OPENSEAT_VOLUME_SHARED`."
        ),
        "{ran:#?}"
    );
    assert_eq!(mock.calls("GET", &format!("/api/v1/changes/{id}")).len(), 2);
    // Without a path it is `/mnt/<volume>`. Whether the space may write is
    // always said.
    let body: PutMount = mock.calls("PUT", MOUNTED)[0].json();
    assert_eq!((body.path.as_str(), body.read_only), ("/mnt/shared", true));

    // It is mounted by now: another path changes the mount, and that is said.
    let ran = volume(
        &mock,
        &[
            "mount",
            "analytics",
            "shared",
            "demo",
            "/mnt/data/in",
            "--no-wait",
            "--json",
        ],
        "",
    )
    .expect(0);
    assert!(
        flat(&ran.stderr)
            .contains("It is mounted there at `/mnt/shared`, read-only; that mount is replaced."),
        "{ran:#?}"
    );
    assert_eq!(ran.parse::<Change>().state, ChangeState::Queued);
    let body: serde_json::Value = mock.calls("PUT", MOUNTED)[1].json();
    assert_eq!(
        body,
        serde_json::json!({"path": "/mnt/data/in", "read_only": false})
    );
}

#[test]
fn a_mount_without_instances_is_there_at_once() {
    let mock = volume_mock(Some(a_volume("ready")), vec![None], |r| {
        let mut now = mounted_in_demo("/mnt/shared", false);
        now["warnings"] = serde_json::json!(["Locks do not work here."]);
        match r.method.as_str() {
            "PUT" => json(200, &now),
            _ => json(200, &a_volume("ready")),
        }
    });
    let ran = volume(&mock, &["mount", "analytics", "shared", "demo"], "").expect(0);
    assert!(
        flat(&ran.stdout).contains(
            "Mounted `shared` in `demo` at `/mnt/shared`, read and write; no instance had to be replaced."
        ),
        "{ran:#?}"
    );
    assert!(
        ran.stderr.contains("warning: Locks do not work here."),
        "{ran:#?}"
    );

    let mock = volume_mock(
        Some(mounted_in_demo("/mnt/shared", false)),
        vec![None],
        |_| json(200, &a_volume("ready")),
    );
    let ran = volume(&mock, &["unmount", "analytics", "shared", "demo"], "").expect(0);
    assert!(
        ran.stdout
            .contains("Unmounted `shared` from `demo`; no instance had to be replaced."),
        "{ran:#?}"
    );
}

#[test]
fn a_volume_is_unmounted_and_the_change_is_followed() {
    let id = ChangeId::new();
    let mock = volume_mock(
        Some(mounted_in_demo("/mnt/data", false)),
        vec![Some(a_volume("ready"))],
        move |r| {
            if r.method == "DELETE" {
                assert!(r.is("DELETE", MOUNTED) && r.body.is_empty(), "{r:?}");
                return json(
                    202,
                    &change(id, ChangeKind::Settings, ChangeState::Starting),
                );
            }
            json(
                200,
                &change(id, ChangeKind::Settings, ChangeState::Succeeded),
            )
        },
    );
    let unmount = ["unmount", "analytics", "shared", "demo"];
    let ran = volume(&mock, &unmount, "").expect(0);
    assert!(
        flat(&ran.stderr).contains(
            "This takes the volume `shared`, at `/mnt/data`, from the space `demo`. What is in it \
             stays. The instances of `demo` are replaced; a run that is going keeps the mounts it \
             has."
        ),
        "{ran:#?}"
    );
    assert!(
        ran.stdout
            .contains("Unmounted `shared` from `demo`; the instances were replaced."),
        "{ran:#?}"
    );
    // It is gone: nothing is sent.
    let ran = volume(&mock, &unmount, "").expect(2);
    assert!(
        flat(&ran.stderr).contains("the space `demo` does not mount the volume `shared`"),
        "{ran:#?}"
    );
    assert_eq!(mock.calls("DELETE", MOUNTED).len(), 1);
}

#[test]
fn a_mount_that_failed_or_was_lost_says_what_is_mounted_now() {
    let id = ChangeId::new();
    let failed = move |r: &Recorded| {
        if r.method != "GET" {
            return json(
                202,
                &change(id, ChangeKind::Settings, ChangeState::Starting),
            );
        }
        let mut ended = change(id, ChangeKind::Settings, ChangeState::Failed);
        ended.error =
            Some(Error::new(ErrorCode::SettingsNewSpecNotReady, "It did not start.").into());
        json(200, &ended)
    };
    let mount = ["mount", "analytics", "shared", "demo"];
    let is_there = "`demo` mounts the volume `shared` at `/mnt/shared`, read and write, by now.";
    let is_not = "`demo` does not mount the volume `shared` now.";
    for (now, said) in [
        (mounted_in_demo("/mnt/shared", false), is_there),
        (a_volume("ready"), is_not),
    ] {
        let mock = volume_mock(Some(a_volume("ready")), vec![Some(now.clone())], failed);
        let ran = volume(&mock, &mount, "").expect(1);
        assert!(
            ran.stderr.contains("settings.new_spec_not_ready"),
            "{ran:#?}"
        );
        assert!(flat(&ran.stderr).contains(said), "{said}: {ran:#?}");
        // The connection is lost with the first answer, or while the change
        // is followed.
        let mock = volume_mock(Some(a_volume("ready")), vec![Some(now.clone())], |_| {
            Some(Reply::Cut)
        });
        let ran = volume(&mock, &mount, "").expect(4);
        let shown = flat(&ran.stderr);
        assert!(shown.contains(said), "{said}: {ran:#?}");
        assert!(shown.contains("The Hub may still be at it"), "{ran:#?}");
        assert_eq!(mock.calls("PUT", MOUNTED).len(), 1);
        let mock = volume_mock(Some(a_volume("ready")), vec![Some(now)], move |r| {
            (r.method == "PUT")
                .then(|| {
                    json(
                        202,
                        &change(id, ChangeKind::Settings, ChangeState::Starting),
                    )
                })
                .flatten()
                .or(Some(Reply::Cut))
        });
        let ran = volume(&mock, &mount, "").expect(4);
        assert!(flat(&ran.stderr).contains(said), "{said}: {ran:#?}");
    }
    // A plain refusal is a plain refusal, with a step that fits.
    for (code, next) in [
        (ErrorCode::VolumeWriterTaken, "--shared-writers on"),
        (ErrorCode::DeployInProgress, "Wait until that has ended"),
    ] {
        let mock = volume_mock(
            Some(a_volume("ready")),
            vec![Some(a_volume("ready"))],
            move |_| error(code, "Not now."),
        );
        let ran = volume(&mock, &mount, "").expect(1);
        assert!(ran.stderr.contains(next), "{ran:#?}");
        assert!(!ran.stderr.contains("by now"), "{ran:#?}");
        assert!(!ran.stderr.contains(is_not), "{ran:#?}");
        assert!(!ran.stderr.contains("openseat deploy --wait"), "{ran:#?}");
    }
}

#[test]
fn a_volumes_texts_cannot_steer_the_terminal() {
    let text = "m\u{1b}[31ma\u{202e}in";
    let volume_now = volume_with(
        "ready",
        serde_json::json!({
            "backend": text,
            "mounts": [{"space": "demo", "path": text, "read_only": false}],
        }),
    );
    let listed = volume_now.clone();
    let mock = Mock::start(move |r| {
        if r.is("GET", VOLUMES) {
            return json(200, &[&listed]);
        }
        r.path
            .starts_with(SHARED)
            .then(|| json(200, &volume_now))
            .flatten()
    });
    for args in [
        &["list", "analytics"][..],
        &["show", "analytics", "shared"][..],
        &["mount", "analytics", "shared", "demo"][..],
        &["unmount", "analytics", "shared", "demo"][..],
    ] {
        let ran = volume(&mock, args, "").expect(0);
        assert!(ran.all().contains("m [31ma in"), "{ran:#?}");
        assert!(!ran.all().contains(['\u{1b}', '\u{202e}']), "{ran:#?}");
    }
}

/// Without a path the command chooses one; when the Hub refuses that, it says
/// how to give another. A path that was given is not advised on.
#[test]
fn a_mount_at_a_name_that_is_kept_asks_for_a_path() {
    let mock = volume_mock(Some(unmounted("ready")), vec![None], |_| {
        error(ErrorCode::VolumePathInvalid, "`shared` is kept.")
    });
    let line = ["mount", "analytics", "shared", "demo"];
    let ran = volume(&mock, &line, "").expect(1);
    let advice = "`openseat galaxy volume mount analytics shared demo /mnt/<PATH>`";
    assert!(flat(&ran.stderr).contains(advice), "{ran:#?}");
    let ran = volume(&mock, &[&line[..], &["/mnt/shim"]].concat(), "").expect(1);
    assert!(!flat(&ran.stderr).contains(advice), "{ran:#?}");
}

/// The answer to a creation was lost, and the volume is being removed: it was
/// not made.
#[test]
fn a_volume_that_is_removed_after_a_lost_answer_was_not_made() {
    let removing = volume_with("removing", serde_json::json!({}));
    let mock = volume_mock(None, vec![Some(removing)], |_| {
        error(ErrorCode::InstanceLost, "the backend went away")
    });
    let line = [
        "create",
        "analytics",
        "shared",
        "--size",
        "1GiB",
        "--kind",
        "process",
    ];
    let ran = volume(&mock, &line, "").expect(1);
    let said = flat(&ran.stderr);
    assert!(said.contains("volume `shared` was not made"), "{ran:#?}");
    assert!(said.contains("volume.create_failed"), "{ran:#?}");
    assert!(!said.contains("Do not create it again"), "{ran:#?}");
    // The Hub removes it later, and until then the name is taken.
    assert!(said.contains("its name is free when"), "{ran:#?}");
}

/// A Hub of the release that has galaxies and no volumes.
#[test]
fn a_hub_without_volumes_is_said() {
    let mock = Mock::start(|r| {
        let list = serde_json::json!({"items": [], "next": null});
        r.is("GET", "/api/v1/galaxies")
            .then(|| json(200, &list))
            .flatten()
    });
    let create = [
        "create",
        "analytics",
        "shared",
        "--size",
        "1GiB",
        "--kind",
        "process",
    ];
    for line in [
        &["list", "analytics"][..],
        &["show", "analytics", "shared"],
        &create,
        &["mount", "analytics", "shared", "demo"],
    ] {
        let ran = volume(&mock, line, "").expect(1);
        assert!(flat(&ran.stderr).contains("has no volumes"), "{ran:#?}");
    }
}

#[test]
fn a_volume_or_a_galaxy_that_is_not_there_is_said() {
    let mock = Mock::start(|r| {
        if r.path.starts_with(VOLUMES) {
            return no_volume();
        }
        r.path
            .starts_with("/api/v1/galaxies/")
            .then(|| error(ErrorCode::GalaxyNotFound, "There is no galaxy `nosuch`."))
            .flatten()
    });
    for command in ["show", "delete", "restore"] {
        let ran = volume(&mock, &[command, "analytics", "shared"], "").expect(1);
        assert!(
            ran.stderr.contains("openseat galaxy volume list"),
            "{ran:#?}"
        );
        assert!(!ran.stderr.contains("[y/N]"), "{ran:#?}");
    }
    let ran = volume(&mock, &["list", "nosuch"], "").expect(1);
    assert!(ran.stderr.contains("galaxy.not_found"), "{ran:#?}");
    let mock = Mock::start(|_| None);
    let ran = volume(&mock, &["list", "analytics"], "").expect(1);
    assert!(ran.stderr.contains("this Hub has no galaxies"), "{ran:#?}");
}
