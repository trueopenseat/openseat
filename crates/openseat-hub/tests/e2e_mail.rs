//! Mail for real (G-3, G-4): the Hub inside this process behind its real
//! listener, with the `process` backend, a clock the test moves, the real
//! `openseat` CLI, and a stand-in SMTP server that records what it
//! receives and can refuse. The rules of the outbox (order, limits, tries,
//! giving up) are tested with fakes in `openseat-deploy/tests/mail.rs`;
//! sending itself, TLS included, in `openseat-mail/tests/smtp.rs`.
//!
//! The scripts need bash.

mod common;
#[path = "../../openseat-mail/tests/support/standin.rs"]
mod smtp;

use common::{Reply, cli_command, http};
use openseat_hub::state::App;
use openseat_hub::{listener, startup};
use openseat_store::model::{AccessRule, Group, Principal, SpaceRole};
use openseat_store::repo::{AccessRepo, EventRepo, GroupRepo, SpaceRepo, UserRepo};
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::config::HubConfig;
use openseat_types::id::GroupId;
use smtp::{Behaviour, Mode, StandIn};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PASSWORD: &str = "a password of the test";
const SMTP_PASSWORD: &str = "smtp-pw-4d9a0c71";
const SPACE: &str = "sales-report";
const MINUTE: i64 = 60_000;

fn real_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

/// The host's clock moved by what the test sets.
struct MovedClock {
    origin: Instant,
    offset: AtomicI64,
}

impl MovedClock {
    fn forward(&self, by: i64) {
        self.offset.fetch_add(by, Ordering::SeqCst);
    }
}

impl openseat_dispatch::Clock for MovedClock {
    fn now(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap()
    }

    fn wall_ms(&self) -> i64 {
        real_ms() + self.offset.load(Ordering::SeqCst)
    }

    fn sleep(&self, duration: Duration) -> openseat_dispatch::clock::Sleep {
        Box::pin(tokio::time::sleep(duration))
    }
}

struct World {
    runtime: tokio::runtime::Runtime,
    dir: tempfile::TempDir,
    port: u16,
    app: Arc<App>,
    clock: Arc<MovedClock>,
    _stop: tokio::sync::watch::Sender<bool>,
    token: String,
    smtp: Option<StandIn>,
}

async fn token_for(app: &App, user: &str, otp: &str, admin: bool) -> String {
    let client: IpAddr = [127, 0, 0, 1].into();
    let mut request = TokenRequest {
        username: user.to_owned(),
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

/// How the Hub reaches the stand-in.
enum Mail {
    /// No `[email]` host.
    Off,
    /// Plain text on loopback, signing in with a password.
    Plain,
    /// A stand-in in `mode`, with its CA as `email.ca_file`.
    Tls(Mode, &'static str),
}

impl World {
    fn start(mail: Mail, more: &str) -> World {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::Builder::new()
            .prefix("osm")
            .tempdir_in("/tmp")
            .unwrap();
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        held.set_nonblocking(true).unwrap();
        let port = held.local_addr().unwrap().port();
        let password_file = dir.path().join("smtp-password");
        std::fs::write(&password_file, format!("{SMTP_PASSWORD}\n")).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&password_file, std::fs::Permissions::from_mode(0o600))
                .unwrap();
        }
        let (smtp, email) = match mail {
            Mail::Off => (None, String::new()),
            Mail::Plain => {
                let standin = runtime.block_on(StandIn::start(Mode::Plain));
                let email = format!(
                    "[email]\nhost = \"127.0.0.1\"\nport = {}\nencryption = \"none\"\n\
                     username = \"hub\"\npassword_file = \"{}\"\n\
                     from = \"Open Seat Hub <hub@example.com>\"\n\
                     allowed_domains = [\"example.com\"]\n",
                    standin.port,
                    password_file.display()
                );
                (Some(standin), email)
            }
            Mail::Tls(mode, name) => {
                let standin = runtime.block_on(StandIn::start_named(mode, name));
                let ca = dir.path().join("smtp-ca.pem");
                std::fs::write(&ca, &standin.ca_pem).unwrap();
                let encryption = if mode == Mode::Tls { "tls" } else { "starttls" };
                let email = format!(
                    "[email]\nhost = \"127.0.0.1\"\nport = {}\nencryption = \"{encryption}\"\n\
                     ca_file = \"{}\"\nfrom = \"hub@example.com\"\n\
                     allowed_domains = [\"example.com\"]\n",
                    standin.port,
                    ca.display()
                );
                (Some(standin), email)
            }
        };
        let text = format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:{port}\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\n[safeguards]\nallow_unprotected = true\n\
             {more}{email}",
            dir.path().display()
        );
        // On Postgres when `OPENSEAT_TEST_POSTGRES` names a server (5.1-C2).
        let text = format!(
            "{text}{}",
            openseat_store::testing_postgres::database_table_for(dir.path())
        );
        let config = HubConfig::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        listener::install_crypto_provider();
        let clock = Arc::new(MovedClock {
            origin: Instant::now(),
            offset: AtomicI64::new(0),
        });
        let (app, token) = runtime.block_on(async {
            let app = startup::build_with_clocks(
                config,
                None,
                Arc::new(openseat_auth::SystemClock),
                openseat_hub::eval_child::Checker::new(env!("CARGO_BIN_EXE_openseat-hub")),
                clock.clone(),
            )
            .await
            .unwrap();
            startup::recover(&app).await.unwrap();
            let otp = app
                .auth
                .init_admin("admin", Some("admin@example.com"))
                .await
                .unwrap()
                .password;
            let token = token_for(&app, "admin", &otp, true).await;
            (app, token)
        });
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let server = startup::server(&app);
        runtime.spawn(async move {
            let tcp = tokio::net::TcpListener::from_std(held).unwrap();
            listener::serve(server, tcp, None, stopping, Duration::from_secs(1)).await;
        });
        for _ in 0..200 {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        World {
            runtime,
            dir,
            port,
            app,
            clock,
            _stop: stop,
            token,
            smtp,
        }
    }

    fn smtp(&self) -> &StandIn {
        self.smtp.as_ref().unwrap()
    }

    fn api_as(&self, token: &str, method: &str, path: &str, json: Option<&str>) -> Reply {
        let bearer = format!("Bearer {token}");
        let mut headers = vec![("Authorization", bearer.as_str())];
        if json.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        http(
            self.port,
            method,
            "localhost",
            path,
            &headers,
            json.map(str::as_bytes),
        )
    }

    fn api(&self, method: &str, path: &str, json: Option<&str>) -> Reply {
        self.api_as(&self.token, method, path, json)
    }

    fn cli(&self, dir: &Path, args: &[&str]) -> common::Ran {
        self.cli_as(&self.token, dir, args)
    }

    fn cli_as(&self, token: &str, dir: &Path, args: &[&str]) -> common::Ran {
        let config = self.dir.path().join("cli");
        std::fs::create_dir_all(&config).unwrap();
        let mut command = cli_command(&config, args);
        command
            .current_dir(dir)
            .env("OPENSEAT_SERVER", format!("http://localhost:{}", self.port))
            .env("OPENSEAT_TOKEN", token);
        common::run(command, None)
    }

    /// A user made by the administrator, with a token of their own.
    fn user(&self, name: &str, email: Option<&str>, role: &str) -> String {
        let mut body = serde_json::json!({ "name": name, "role": role });
        if let Some(email) = email {
            body["email"] = email.into();
        }
        let reply = self.api("POST", "/api/v1/users", Some(&body.to_string()));
        assert_eq!(reply.status, 201, "{}", reply.text());
        let otp = reply.json()["one_time_password"]
            .as_str()
            .unwrap()
            .to_owned();
        self.runtime
            .block_on(token_for(&self.app, name, &otp, false))
    }

    fn grant(&self, principal: Principal, role: SpaceRole) {
        self.runtime.block_on(async {
            let space = self.app.store.space_by_name(SPACE).await.unwrap().unwrap();
            self.app
                .store
                .put_access_rule(&AccessRule {
                    created_at: real_ms(),
                    space_id: space.id,
                    principal,
                    role,
                    galaxy_bound: false,
                })
                .await
                .unwrap();
        });
    }

    fn user_id(&self, name: &str) -> openseat_types::id::UserId {
        self.runtime
            .block_on(async { self.app.store.user_by_name(name).await.unwrap().unwrap().id })
    }

    fn group(&self, name: &str, members: &[&str]) -> GroupId {
        let ids: Vec<_> = members.iter().map(|m| self.user_id(m)).collect();
        self.runtime.block_on(async {
            let group = Group {
                id: GroupId::new(),
                created_at: real_ms(),
                updated_at: real_ms(),
                revision: 1,
                name: name.to_owned(),
                source: openseat_store::model::LOCAL_SOURCE.to_owned(),
            };
            self.app.store.insert_group(&group).await.unwrap();
            for id in ids {
                self.app
                    .store
                    .add_group_member(group.id, id, real_ms())
                    .await
                    .unwrap();
            }
            group.id
        })
    }

    /// A bash script whose behaviour the test chooses by writing `mode`:
    /// `ok`, `fail` or `slow`.
    fn project(&self, name: &str, title: &str, job: &str) -> PathBuf {
        let dir = self.dir.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let mode = self.dir.path().join("mode");
        std::fs::write(&mode, "ok").unwrap();
        std::fs::write(
            dir.join("openseat.toml"),
            format!(
                "schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"script-bash\"\n\
                 title = {}\n\n[access]\nvisibility = \"all_users\"\n\n[job]\n{job}",
                toml_string(title)
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("main.sh"),
            format!(
                "#!/bin/bash\necho LOG-MARKER-71\nmkdir -p \"$OPENSEAT_OUTPUT_DIR\" 2>/dev/null\n\
                 echo OUTPUT-MARKER-72 > \"${{OPENSEAT_OUTPUT_DIR:-.}}/index.html\" 2>/dev/null\n\
                 case $(cat {}) in\n  fail) exit 3;;\n  slow) sleep 300;;\nesac\n",
                mode.display()
            ),
        )
        .unwrap();
        dir
    }

    fn set_mode(&self, mode: &str) {
        std::fs::write(self.dir.path().join("mode"), mode).unwrap();
    }

    /// Starts a run and waits for its end. Returns the run.
    fn run_to_end(&self, mode: &str) -> serde_json::Value {
        self.set_mode(mode);
        let reply = self.api("POST", &format!("/api/v1/spaces/{SPACE}/runs"), Some("{}"));
        assert_eq!(reply.status, 202, "{}", reply.text());
        let id = reply.json()["id"].as_str().unwrap().to_owned();
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let run = self.api("GET", &format!("/api/v1/runs/{id}"), None).json();
            let state = run["state"].as_str().unwrap();
            if !["queued", "running"].contains(&state) {
                return run;
            }
            assert!(Instant::now() < deadline, "the run did not end: {run}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Waits until the stand-in has `count` mails and the outbox is empty,
    /// so that no more can come.
    fn mails(&self, count: usize) -> Vec<smtp::Received> {
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.smtp().mails().len() < count || !self.outbox().is_empty() {
            assert!(
                Instant::now() < deadline,
                "{} mails, not {count}: {:?}",
                self.smtp().mails().len(),
                self.smtp()
                    .mails()
                    .iter()
                    .map(|m| m.to.clone())
                    .collect::<Vec<_>>()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        let mails = self.smtp().mails();
        assert_eq!(mails.len(), count, "{:?}", recipients(&mails));
        mails
    }

    fn events(&self, kind: &str) -> Vec<serde_json::Value> {
        self.runtime.block_on(async {
            let space = self.app.store.space_by_name(SPACE).await.unwrap().unwrap();
            self.app
                .store
                .list_events(Some(space.id), None, 1000)
                .await
                .unwrap()
                .into_iter()
                .filter(|e| e.kind == kind)
                .map(|e| serde_json::to_value(&e).unwrap())
                .collect()
        })
    }

    /// Waits for the events of `kind` to be written.
    fn events_until(&self, kind: &str, count: usize) -> Vec<serde_json::Value> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let found = self.events(kind);
            if found.len() >= count {
                return found;
            }
            assert!(Instant::now() < deadline, "no {count} {kind} events");
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Waits until the stand-in has seen `count` RCPT commands.
    fn rcpts_until(&self, count: usize, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        loop {
            let seen = self
                .smtp()
                .commands()
                .iter()
                .filter(|c| c.to_ascii_uppercase().starts_with("RCPT"))
                .count();
            if seen >= count {
                return true;
            }
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// `PATCH` with the revision just read.
    fn patch(&self, path: &str, body: &str) {
        let revision = self.api("GET", path, None).json()["revision"].to_string();
        let bearer = format!("Bearer {}", self.token);
        let reply = http(
            self.port,
            "PATCH",
            "localhost",
            path,
            &[
                ("Authorization", bearer.as_str()),
                ("Content-Type", "application/json"),
                ("If-Match", revision.as_str()),
            ],
            Some(body.as_bytes()),
        );
        assert_eq!(reply.status, 200, "{path}: {}", reply.text());
    }

    /// The outbox as it is, for a failure's message.
    fn outbox(&self) -> Vec<(i64, i64)> {
        use openseat_store::repo::MailRepo;
        self.runtime.block_on(async {
            self.app
                .store
                .due_mail(i64::MAX, 100)
                .await
                .unwrap()
                .into_iter()
                .map(|r| (r.attempts, r.next_attempt_at))
                .collect()
        })
    }

    /// Waits until the outbox has rows and each records `attempts` tries
    /// at least.
    fn all_tried(&self, attempts: i64) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let rows = self.outbox();
            if !rows.is_empty() && rows.iter().all(|r| r.0 >= attempts) {
                return;
            }
            assert!(Instant::now() < deadline, "{rows:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Waits until the one row of the outbox records `attempts` tries.
    fn attempts_until(&self, attempts: i64) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.outbox().first().map(|r| r.0) != Some(attempts) {
            assert!(Instant::now() < deadline, "{:?}", self.outbox());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Moves the clock to just after the start of the next hour.
    fn next_hour(&self) {
        let hour = 60 * MINUTE;
        let now = openseat_dispatch::Clock::wall_ms(self.clock.as_ref());
        self.clock.forward((now / hour + 1) * hour + 1_000 - now);
    }

    /// `PUT .../mail` with the revision just read.
    fn set_mail(&self, body: &str) -> Reply {
        self.set_mail_of(SPACE, &self.token, body)
    }

    fn set_mail_of(&self, space: &str, token: &str, body: &str) -> Reply {
        let path = format!("/api/v1/spaces/{space}/mail");
        let read = self.api("GET", &path, None);
        let revision = if read.status == 200 {
            read.json()["revision"].to_string()
        } else {
            "0".to_owned()
        };
        let bearer = format!("Bearer {token}");
        http(
            self.port,
            "PUT",
            "localhost",
            &path,
            &[
                ("Authorization", bearer.as_str()),
                ("Content-Type", "application/json"),
                ("If-Match", revision.as_str()),
            ],
            Some(body.as_bytes()),
        )
    }
}

fn toml_string(text: &str) -> String {
    serde_json::to_string(text).unwrap()
}

fn recipients(mails: &[smtp::Received]) -> Vec<String> {
    let mut all: Vec<String> = mails.iter().flat_map(|m| m.to.clone()).collect();
    all.sort();
    all
}

fn code(reply: &Reply) -> String {
    reply.json()["code"]
        .as_str()
        .unwrap_or_else(|| panic!("no code in {}", reply.text()))
        .to_owned()
}

#[test]
fn g3_mail_goes_to_the_right_people() {
    // Without a server, settings are refused.
    let off = World::start(Mail::Off, "");
    let dir = off.project(SPACE, "Weekly sales", "");
    off.cli(&dir, &["deploy"]).ok();
    let reply = off.set_mail(r#"{"on_failure": ["owner"]}"#);
    assert_eq!(reply.status, 409, "{}", reply.text());
    assert_eq!(code(&reply), "mail.not_configured");
    let reply = off.api(
        "POST",
        "/api/v1/admin/mail/test",
        Some(r#"{"to": "a@example.com"}"#),
    );
    assert_eq!(code(&reply), "mail.not_configured");
    drop(off);

    let w = World::start(Mail::Plain, "");
    let dir = w.project(SPACE, "Weekly sales", "");
    w.cli(&dir, &["deploy"]).ok();

    // Refusals.
    for (body, status, expected) in [
        (
            r#"{"on_success": ["x@other.org"]}"#,
            400,
            "mail.recipient_not_allowed",
        ),
        (
            r#"{"on_success": ["x@sales.example.com"]}"#,
            400,
            "mail.recipient_not_allowed",
        ),
        (
            r#"{"on_success": ["x@example.com\nBcc: y@example.com"]}"#,
            400,
            "mail.invalid",
        ),
        (
            r#"{"on_success": ["Bob <x@example.com>"]}"#,
            400,
            "mail.invalid",
        ),
        (
            r#"{"on_success": ["\"x\"@example.com"]}"#,
            400,
            "mail.invalid",
        ),
        (
            r#"{"on_success": ["x@y@example.com"]}"#,
            400,
            "mail.invalid",
        ),
    ] {
        let reply = w.set_mail(body);
        assert_eq!(reply.status, status, "{body}: {}", reply.text());
        assert_eq!(code(&reply), expected, "{body}");
    }
    let reply = w.api(
        "POST",
        "/api/v1/spaces",
        Some(r#"{"name": "api-service", "type": "fastapi"}"#),
    );
    assert_eq!(reply.status, 201, "{}", reply.text());
    let reply = w.set_mail_of("api-service", &w.token, r#"{"on_failure": ["owner"]}"#);
    assert_eq!(reply.status, 409, "{}", reply.text());
    assert_eq!(code(&reply), "mail.not_job");

    // The people: a collaborator, a named viewer, a group of two, and
    // some who must get nothing.
    let carl = w.user("carl", Some("carl@example.com"), "publisher");
    w.user("vera", Some("vera@example.com"), "viewer");
    w.user("gina", Some("gina@example.com"), "viewer");
    w.user("gus", Some("gus@example.com"), "viewer");
    w.user("noel", None, "viewer");
    let otto = w.user("otto", Some("otto@example.com"), "viewer");
    w.user("dora", Some("dora@example.com"), "viewer");
    // Visible to all users, but named nowhere.
    w.user("nina", Some("nina@example.com"), "viewer");
    w.patch("/api/v1/users/dora", r#"{"disabled": true}"#);
    w.grant(Principal::User(w.user_id("carl")), SpaceRole::Collaborator);
    w.grant(Principal::User(w.user_id("vera")), SpaceRole::Viewer);
    w.grant(Principal::User(w.user_id("noel")), SpaceRole::Viewer);
    let readers = w.group("readers", &["gina", "gus", "otto", "dora"]);
    w.grant(Principal::Group(readers), SpaceRole::Viewer);
    // Otto switches all mail off himself, through the CLI.
    let ran = w.cli_as(&otto, &dir, &["account", "mail", "off"]);
    assert_eq!(ran.code, 0, "{}", ran.all());
    let shown = w.api("GET", "/api/v1/users/otto", None).json();
    assert_eq!(shown["mail_off"], true, "{shown}");

    // A collaborator may read the settings but not set them.
    let reply = w.set_mail_of(SPACE, &carl, r#"{"on_failure": ["owner"]}"#);
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert_eq!(code(&reply), "auth.forbidden");

    // The owner sets them with the CLI.
    let ran = w.cli(
        &dir,
        &[
            "mail",
            SPACE,
            "--on-success",
            "viewers,finance@example.com",
            "--on-failure",
            "owner",
        ],
    );
    assert_eq!(ran.code, 0, "{}", ran.all());
    assert!(
        ran.stdout.contains("viewers, finance@example.com"),
        "{}",
        ran.all()
    );
    let shown = w.api_as(&carl, "GET", &format!("/api/v1/spaces/{SPACE}/mail"), None);
    assert_eq!(shown.status, 200, "{}", shown.text());
    assert_eq!(shown.json()["set_by"], "admin");
    // A change sent with a revision that is no longer the stored one is
    // refused: it would undo the change made meanwhile. Without one, the
    // request is refused too.
    let stale = (shown.json()["revision"].as_i64().unwrap() - 1).to_string();
    let bearer = format!("Bearer {}", w.token);
    let path = format!("/api/v1/spaces/{SPACE}/mail");
    for (if_match, status, expected) in [
        (Some(stale.as_str()), 409, "conflict.revision"),
        (None, 400, "request.invalid"),
    ] {
        let mut headers = vec![
            ("Authorization", bearer.as_str()),
            ("Content-Type", "application/json"),
        ];
        if let Some(revision) = if_match {
            headers.push(("If-Match", revision));
        }
        let reply = http(
            w.port,
            "PUT",
            "localhost",
            &path,
            &headers,
            Some(br#"{"on_failure": []}"#),
        );
        assert_eq!(reply.status, status, "{}", reply.text());
        assert_eq!(code(&reply), expected);
    }
    let shown = w.api("GET", &path, None).json();
    assert_eq!(shown["on_failure"], serde_json::json!(["owner"]), "{shown}");

    // A run that succeeded: four mails, one recipient each.
    let run = w.run_to_end("ok");
    assert_eq!(run["state"], "succeeded", "{run}");
    let mails = w.mails(4);
    for mail in &mails {
        assert_eq!(mail.to.len(), 1);
    }
    assert_eq!(
        recipients(&mails),
        [
            "finance@example.com",
            "gina@example.com",
            "gus@example.com",
            "vera@example.com"
        ]
    );
    let to_vera = mails.iter().find(|m| m.to == ["vera@example.com"]).unwrap();
    assert_eq!(
        to_vera.header("Subject").unwrap(),
        format!("[localhost] {SPACE}: run succeeded")
    );
    assert!(to_vera.body().contains("you are a viewer of sales-report"));
    let to_finance = mails
        .iter()
        .find(|m| m.to == ["finance@example.com"])
        .unwrap();
    assert!(
        to_finance
            .body()
            .contains("the owner of sales-report listed this address")
    );

    // A failed and a timed-out run: one mail each, to the owner.
    let run = w.run_to_end("fail");
    assert_eq!(run["state"], "failed", "{run}");
    let mails = w.mails(5);
    assert_eq!(mails[4].to, ["admin@example.com"]);
    assert!(mails[4].body().contains("Result:   failed (run.failed)"));
    w.patch(
        &format!("/api/v1/spaces/{SPACE}"),
        r#"{"settings": {"job": {"run_timeout": "2s"}}}"#,
    );
    let run = w.run_to_end("slow");
    assert_eq!(run["state"], "timed_out", "{run}");
    let mails = w.mails(6);
    assert_eq!(mails[5].to, ["admin@example.com"]);
    assert_eq!(
        mails[5].header("Subject").unwrap(),
        format!("[localhost] {SPACE}: run timed out")
    );

    // A cancelled run causes none.
    w.set_mode("slow");
    let reply = w.api("POST", &format!("/api/v1/spaces/{SPACE}/runs"), Some("{}"));
    let id = reply.json()["id"].as_str().unwrap().to_owned();
    let reply = w.api("POST", &format!("/api/v1/runs/{id}/cancel"), None);
    assert!(reply.status < 300, "{}", reply.text());
    let deadline = Instant::now() + Duration::from_secs(60);
    while w.api("GET", &format!("/api/v1/runs/{id}"), None).json()["state"] != "cancelled" {
        assert!(Instant::now() < deadline, "the run was not cancelled");
        std::thread::sleep(Duration::from_millis(100));
    }
    w.mails(6);

    // The owner is also a named viewer: one mail per run.
    w.grant(Principal::User(w.user_id("admin")), SpaceRole::Viewer);
    let reply = w.set_mail(r#"{"on_success": [], "on_failure": ["owner", "viewers"]}"#);
    assert_eq!(reply.status, 200, "{}", reply.text());
    w.run_to_end("fail");
    let mails = w.mails(10);
    assert_eq!(
        recipients(&mails[6..]),
        [
            "admin@example.com",
            "gina@example.com",
            "gus@example.com",
            "vera@example.com"
        ]
    );

    // Removed from the rules after the run ended and before the mail was
    // sent, while the stand-in is held back: no mail.
    w.smtp().set(Behaviour::Drop);
    w.run_to_end("fail");
    // The try is recorded before the rule goes and the clock moves on.
    w.all_tried(1);
    let vera = w.user_id("vera");
    w.runtime.block_on(async {
        let space = w.app.store.space_by_name(SPACE).await.unwrap().unwrap();
        w.app
            .store
            .delete_access_rule(space.id, Principal::User(vera))
            .await
            .unwrap();
    });
    w.smtp().set(Behaviour::Normal);
    w.clock.forward(MINUTE);
    let mails = w.mails(13);
    assert_eq!(
        recipients(&mails[10..]),
        ["admin@example.com", "gina@example.com", "gus@example.com"]
    );

    // The test mail: delivered and answered; with the stand-in gone, the
    // error.
    let ran = w.cli(&dir, &["admin", "mail", "test", "ops@example.com"]);
    assert_eq!(ran.code, 0, "{}", ran.all());
    assert!(ran.stdout.contains("250"), "{}", ran.all());
    let mails = w.mails(14);
    assert_eq!(mails[13].to, ["ops@example.com"]);
    let reply = w.api(
        "POST",
        "/api/v1/admin/mail/test",
        Some(r#"{"to": "ops@example.com"}"#),
    );
    assert_eq!(reply.json()["accepted"], true, "{}", reply.text());
    w.smtp().set(Behaviour::Drop);
    let reply = w.api(
        "POST",
        "/api/v1/admin/mail/test",
        Some(r#"{"to": "ops@example.com"}"#),
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.json()["accepted"], false, "{}", reply.text());
    assert!(reply.json()["error"].as_str().is_some());
    // The Hub answered, so the CLI ends with 1, not with the 4 of a Hub
    // that cannot be reached.
    let ran = w.cli(&dir, &["admin", "mail", "test", "ops@example.com"]);
    assert_eq!(ran.code, 1, "{}", ran.all());
    assert!(
        ran.stdout.contains("The mail was not sent"),
        "{}",
        ran.all()
    );
    // Not to the administrator alone.
    let reply = w.api_as(
        &carl,
        "POST",
        "/api/v1/admin/mail/test",
        Some(r#"{"to": "ops@example.com"}"#),
    );
    assert_eq!(reply.status, 403, "{}", reply.text());
}

#[test]
fn g4_mail_does_not_weaken_access_or_hide_a_failure() {
    let w = World::start(Mail::Plain, "[limits]\nmail_per_space_per_hour = 3\n");
    let dir = w.project(SPACE, "Report", "");
    w.cli(&dir, &["deploy"]).ok();
    // A deployment refuses a title with a line break; one that is stored
    // anyway, by an older release or by hand, must still do no harm.
    w.runtime.block_on(async {
        let mut space = w.app.store.space_by_name(SPACE).await.unwrap().unwrap();
        space.title = Some("Report\r\nBcc: x@evil.example".into());
        w.app.store.update_space(&space).await.unwrap();
    });
    // An alias, made the primary address: the mail still names the
    // generated one.
    let ran = w.cli(&dir, &["addresses", "add", SPACE, "sales-alias"]);
    assert_eq!(ran.code, 0, "{}", ran.all());
    let ran = w.cli(&dir, &["addresses", "set-primary", SPACE, "sales-alias"]);
    assert_eq!(ran.code, 0, "{}", ran.all());
    for i in 1..=5 {
        let name = format!("viewer{i}");
        w.user(&name, Some(&format!("{name}@example.com")), "viewer");
        w.grant(Principal::User(w.user_id(&name)), SpaceRole::Viewer);
    }

    // The body: the generated address, the title on one line, no output
    // and no log; the subject without the title.
    let reply = w.set_mail(r#"{"on_success": ["owner"], "on_failure": ["owner", "viewers"]}"#);
    assert_eq!(reply.status, 200, "{}", reply.text());
    w.run_to_end("ok");
    let mails = w.mails(1);
    let mail = &mails[0];
    assert_eq!(mail.to, ["admin@example.com"]);
    let body = mail.body();
    assert!(
        body.contains(&format!("Open: https://{SPACE}.apps.test/\n")),
        "{body}"
    );
    assert!(!body.contains("sales-alias"), "{body}");
    assert!(
        body.contains("Title:    Report Bcc: x@evil.example\n"),
        "{body}"
    );
    assert!(!body.contains("OUTPUT-MARKER-72") && !body.contains("LOG-MARKER-71"));
    assert!(mail.header("Bcc").is_none());
    assert!(!mail.header("Subject").unwrap().contains("Report"));
    assert!(
        !w.smtp()
            .commands()
            .iter()
            .any(|c| c.contains("evil.example"))
    );
    assert_eq!(mail.header("Auto-Submitted").unwrap(), "auto-generated");

    // A failed run mails the owner and three others; the rest are
    // dropped, and said so once. The mail above counted against this
    // hour; the clock goes to the start of the next one.
    w.next_hour();
    w.run_to_end("fail");
    let mails = w.mails(5);
    assert_eq!(mails[1].to, ["admin@example.com"]);
    assert!(mails[1].body().contains("Log: openseat runs log "));
    let limited = w.events_until("mail.rate_limited", 1);
    assert_eq!(limited[0]["detail"]["dropped"], 2, "{limited:?}");
    // A second failed run in the same hour: the owner, and nobody else.
    w.run_to_end("fail");
    let mails = w.mails(6);
    assert_eq!(mails[5].to, ["admin@example.com"]);
    assert_eq!(w.events("mail.rate_limited").len(), 1);

    // Refused for now: the run is complete at once, and the mail is tried
    // after 1, 5 and 30 minutes, then given up after a day. In an hour of
    // its own, away from the limit.
    w.next_hour();
    let reply = w.set_mail(r#"{"on_success": ["owner"]}"#);
    assert_eq!(reply.status, 200, "{}", reply.text());
    w.smtp().set(Behaviour::RefuseForNow);
    let rcpts = |w: &World| {
        w.smtp()
            .commands()
            .iter()
            .filter(|c| c.to_ascii_uppercase().starts_with("RCPT"))
            .count()
    };
    let before = rcpts(&w);
    let run = w.run_to_end("ok");
    assert_eq!(run["state"], "succeeded");
    assert!(run["finished_at"].is_string(), "{run}");
    assert!(w.rcpts_until(before + 1, Duration::from_secs(20)));
    w.attempts_until(1);
    for (wait, tries) in [(1, 2), (5, 3), (30, 4)] {
        w.clock.forward(wait * MINUTE - 20_000);
        assert!(
            !w.rcpts_until(before + tries, Duration::from_secs(6)),
            "tried before {wait} minutes"
        );
        w.clock.forward(20_000);
        assert!(
            w.rcpts_until(before + tries, Duration::from_secs(20)),
            "not tried after {wait} minutes: {:?} at {}",
            w.outbox(),
            openseat_dispatch::Clock::wall_ms(w.clock.as_ref())
        );
        // The clock moves on only once the try is recorded.
        w.attempts_until(tries as i64);
    }
    w.clock.forward(24 * 60 * MINUTE);
    let failed = w.events_until("mail.send_failed", 1);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["detail"]["run"], run["id"]);
    assert!(!failed[0].to_string().contains('@'), "{failed:?}");

    // Refused for good: one attempt.
    w.smtp().set(Behaviour::RefuseForGood);
    let before = rcpts(&w);
    w.run_to_end("ok");
    assert!(w.rcpts_until(before + 1, Duration::from_secs(20)));
    w.clock.forward(10 * MINUTE);
    assert!(!w.rcpts_until(before + 2, Duration::from_secs(8)));
    w.events_until("mail.send_failed", 2);

    // The password is in no event and no answer, though the stand-in was
    // given it.
    w.runtime.block_on(async {
        for event in w.app.store.list_events(None, None, 10_000).await.unwrap() {
            let text = serde_json::to_string(&event).unwrap();
            assert!(!text.contains(SMTP_PASSWORD), "{text}");
        }
    });
    w.smtp().set(Behaviour::RefuseSignIn);
    let reply = w.api(
        "POST",
        "/api/v1/admin/mail/test",
        Some(r#"{"to": "ops@example.com"}"#),
    );
    assert_eq!(reply.json()["accepted"], false, "{}", reply.text());
    assert!(reply.text().contains("535"), "{}", reply.text());
    assert!(!reply.text().contains(SMTP_PASSWORD));
}

#[test]
fn g4_no_mail_without_starttls_or_to_a_certificate_for_another_name() {
    let test = r#"{"to": "ops@example.com"}"#;
    // STARTTLS required, not offered.
    let w = World::start(Mail::Tls(Mode::Plain, "127.0.0.1"), "");
    let reply = w.api("POST", "/api/v1/admin/mail/test", Some(test));
    assert_eq!(reply.json()["accepted"], false, "{}", reply.text());
    assert!(reply.text().contains("STARTTLS"), "{}", reply.text());
    assert!(w.smtp().mails().is_empty());
    assert!(!w.smtp().commands().iter().any(|c| c.starts_with("MAIL")));
    drop(w);

    // A certificate of the trusted CA, for another name.
    for mode in [Mode::StartTls, Mode::Tls] {
        let w = World::start(Mail::Tls(mode, "mail.example.org"), "");
        let reply = w.api("POST", "/api/v1/admin/mail/test", Some(test));
        assert_eq!(reply.json()["accepted"], false, "{}", reply.text());
        assert!(
            reply.text().to_ascii_lowercase().contains("certificate"),
            "{}",
            reply.text()
        );
        assert!(w.smtp().mails().is_empty());
    }

    // The right name: delivered.
    let w = World::start(Mail::Tls(Mode::StartTls, "127.0.0.1"), "");
    let reply = w.api("POST", "/api/v1/admin/mail/test", Some(test));
    assert_eq!(reply.json()["accepted"], true, "{}", reply.text());
    assert_eq!(w.smtp().mails().len(), 1);
}

#[test]
fn g4_check_refuses_plain_text_mail_to_a_host_that_is_not_loopback() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.toml");
    let base = format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8443\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
         [email]\nfrom = \"hub@example.com\"\nencryption = \"none\"\n",
        dir.path().display()
    );
    std::fs::write(&path, format!("{base}host = \"mail.example.com\"\n")).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (report, ok) = runtime.block_on(openseat_hub::check::run(&path));
    assert!(!ok, "{report}");
    assert!(report.contains("INVALID"), "{report}");
    assert!(report.contains("email.encryption"), "{report}");
    // On loopback it is accepted.
    std::fs::write(&path, format!("{base}host = \"127.0.0.1\"\n")).unwrap();
    let (report, _) = runtime.block_on(openseat_hub::check::run(&path));
    assert!(!report.contains("INVALID"), "{report}");
    assert!(
        report.contains("mail:\n  server 127.0.0.1:25 with none"),
        "{report}"
    );
}
