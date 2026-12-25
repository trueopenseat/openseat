//! Following a branch for real (acceptance gates G-5 and G-6): the Hub in
//! this process behind its real listener, with the `process` backend, the
//! stand-in GitHub of `common/standin.rs`, the stand-in SMTP server of
//! `openseat-mail`, the real `openseat` CLI, and a clock the test moves
//! one polling interval at a time. The spaces are bash scripts, so nothing
//! is built.
//!
//! The wall clock the Hub sees stands still except when the test moves
//! it, so a poll is due only after a move. The follower's own task runs
//! as in production; the test also asks for a look after each move, and
//! waits for the fetches it started. Looks happen one at a time, so when
//! that call returns, the poll of the moment has been made by one of the
//! two, and what the stand-in recorded is complete.
//!
//! What needs a held deployment, a fake owner check or a fake mail server
//! is tested in `openseat-deploy/tests/follow.rs`.

mod common;
#[path = "../../openseat-mail/tests/support/standin.rs"]
mod smtp;
#[path = "common/standin.rs"]
mod standin;

use common::{Ran, Reply, cli_command, http};
use openseat_hub::state::App;
use openseat_hub::{listener, startup};
use openseat_store::model::{self, AccessRule, Principal, ServerRole, SpaceRole};
use openseat_store::repo::{
    AccessRepo, DeploymentRepo, EventRepo, IntegrationRepo, SpaceRepo, UserRepo,
};
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::api::integrations::{IntegrationKind, Sensitive, Template};
use openseat_types::config::HubConfig;
use openseat_types::id::{IntegrationId, SpaceId, UserId};
use standin::{Account, CLIENT_SECRET, StandIn, sha, tarball};
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PASSWORD: &str = "a password of the test";
const SMTP_PASSWORD: &str = "smtp-pw-7c1e2b90";
const SPACE: &str = "sales-report";
const REPOSITORY: &str = "acme/reports";
/// `sources.poll_interval`, and a millisecond more.
const INTERVAL_MS: i64 = 60_001;
const DAY_MS: i64 = 86_400_000;

fn real_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

/// A wall clock that moves only when the test moves it; the monotonic
/// clock, which deployments time their steps with, is the host's.
struct MovedClock {
    origin: Instant,
    wall: AtomicI64,
}

impl MovedClock {
    fn at(wall: i64) -> Self {
        Self {
            origin: Instant::now(),
            wall: AtomicI64::new(wall),
        }
    }

    fn forward(&self, by: i64) {
        self.wall.fetch_add(by, Ordering::SeqCst);
    }
}

impl openseat_dispatch::Clock for MovedClock {
    fn now(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap()
    }

    fn wall_ms(&self) -> i64 {
        self.wall.load(Ordering::SeqCst)
    }

    fn sleep(&self, duration: Duration) -> openseat_dispatch::clock::Sleep {
        Box::pin(tokio::time::sleep(duration))
    }
}

/// What outlives one Hub process: its directory and the stand-ins.
struct Place {
    dir: tempfile::TempDir,
    /// The content type of the space.
    content_type: &'static str,
    si: StandIn,
    /// The stand-in SMTP server, and the runtime it runs on.
    smtp: smtp::StandIn,
    _smtp_runtime: tokio::runtime::Runtime,
}

impl Place {
    fn new() -> Place {
        Place::of("script-bash")
    }

    fn of(content_type: &'static str) -> Place {
        let dir = tempfile::Builder::new()
            .prefix("osf")
            .tempdir_in("/tmp")
            .unwrap();
        let si = StandIn::start(dir.path());
        let smtp_runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let smtp = smtp_runtime.block_on(smtp::StandIn::start(smtp::Mode::Plain));
        let password_file = dir.path().join("smtp-password");
        std::fs::write(&password_file, format!("{SMTP_PASSWORD}\n")).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&password_file, std::fs::Permissions::from_mode(0o600))
                .unwrap();
        }
        Place {
            dir,
            content_type,
            si,
            smtp,
            _smtp_runtime: smtp_runtime,
        }
    }

    fn email_config(&self) -> String {
        format!(
            "[email]\nhost = \"127.0.0.1\"\nport = {}\nencryption = \"none\"\n\
             username = \"hub\"\npassword_file = \"{}\"\n\
             from = \"hub@example.com\"\nallowed_domains = [\"example.com\"]\n",
            self.smtp.port,
            self.dir.path().join("smtp-password").display()
        )
    }
}

/// What a restarted Hub takes over from the one before.
struct Carry {
    admin: String,
    carl: String,
    dora: String,
    space: SpaceId,
    carl_id: UserId,
    dora_id: UserId,
    wall: i64,
}

struct World {
    runtime: tokio::runtime::Runtime,
    place: Arc<Place>,
    port: u16,
    app: Arc<App>,
    clock: Arc<MovedClock>,
    _stop: tokio::sync::watch::Sender<bool>,
    admin: String,
    carl: String,
    dora: String,
    space: SpaceId,
    carl_id: UserId,
    dora_id: UserId,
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

/// A new token of a user whose password is set: a sign-in in person.
async fn sign_in(app: &App, user: &str) -> String {
    let request = TokenRequest {
        username: user.to_owned(),
        password: PASSWORD.to_owned(),
        label: "test".to_owned(),
        admin: false,
        provider: None,
    };
    app.auth
        .exchange_password(&request, [127, 0, 0, 1].into())
        .await
        .unwrap()
        .token
}

fn project(schedule: Option<&str>) -> String {
    let job = schedule
        .map(|s| format!("\n[job]\nschedule = \"{s}\"\n"))
        .unwrap_or_default();
    format!("schema_version = 1\n\n[space]\nname = \"{SPACE}\"\ntype = \"script-bash\"\n{job}")
}

/// Starts a Hub on `place`. The first start makes the users, the
/// integration, the connections and the space.
fn start(place: Arc<Place>, follow: bool, first: Option<Carry>) -> World {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    held.set_nonblocking(true).unwrap();
    let port = held.local_addr().unwrap().port();
    let text = format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:{port}\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
         [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\n[safeguards]\nallow_unprotected = true\n\
         [sources]\nfollow = {follow}\npoll_interval = \"1m\"\nfollow_max_idle = \"1d\"\n\
         [rust]\nallow_binary = true\n{1}{2}",
        place.dir.path().display(),
        place.si.hub_config(),
        place.email_config(),
    );
    // On Postgres when `OPENSEAT_TEST_POSTGRES` names a server (5.1-C2).
    let text = format!(
        "{text}{}",
        openseat_store::testing_postgres::database_table_for(place.dir.path())
    );
    let config = HubConfig::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
    listener::install_crypto_provider();
    // Time never goes back across a restart.
    let clock = Arc::new(MovedClock::at(
        first.as_ref().map_or_else(real_ms, |c| c.wall),
    ));
    let app = runtime.block_on(async {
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
        app
    });
    let (stop, stopping) = tokio::sync::watch::channel(false);
    let server = startup::server(&app);
    runtime.spawn(async move {
        let tcp = tokio::net::TcpListener::from_std(held).unwrap();
        listener::serve(server, tcp, None, stopping, Duration::from_secs(1)).await;
    });
    let (admin, carl, dora, space, carl_id, dora_id) = match first {
        Some(c) => (c.admin, c.carl, c.dora, c.space, c.carl_id, c.dora_id),
        None => runtime.block_on(first_start(&app, &place.si, place.content_type)),
    };
    World {
        runtime,
        place,
        port,
        app,
        clock,
        _stop: stop,
        admin,
        carl,
        dora,
        space,
        carl_id,
        dora_id,
    }
}

async fn first_start(
    app: &Arc<App>,
    si: &StandIn,
    content_type: &str,
) -> (String, String, String, SpaceId, UserId, UserId) {
    let otp = app
        .auth
        .init_admin("admin", Some("admin@example.com"))
        .await
        .unwrap()
        .password;
    let admin = token_for(app, "admin", &otp, true).await;
    let principal = app
        .auth
        .authenticate_bearer(&admin, Some([127, 0, 0, 1].into()))
        .await
        .unwrap();
    let mut users = Vec::new();
    for name in ["carl", "dora"] {
        let created = app
            .auth
            .create_user(
                &principal,
                name,
                Some(&format!("{name}@example.com")),
                ServerRole::Publisher,
            )
            .await
            .unwrap();
        let token = token_for(app, name, &created.password, false).await;
        users.push((created.user.id, token));
    }
    let now = real_ms();
    let mut github = model::Integration {
        id: IntegrationId::new(),
        created_at: now,
        updated_at: now,
        revision: 1,
        name: "github".into(),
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
    app.integrations
        .seal_client_secret(&mut github, &Sensitive::new(CLIENT_SECRET))
        .unwrap();
    app.store.insert_integration(&github).await.unwrap();
    for (n, user) in [principal.user.id, users[0].0, users[1].0]
        .into_iter()
        .enumerate()
    {
        connect(app, si, &github, user, &format!("{}", 1001 + n)).await;
    }
    let (space, _) = app
        .deployer
        .ensure_space(
            &SPACE.parse().unwrap(),
            content_type,
            None,
            None,
            principal.user.id,
        )
        .await
        .unwrap();
    for (user, _) in &users {
        grant(app, space.id, *user, SpaceRole::Collaborator).await;
    }
    (
        admin,
        users[0].1.clone(),
        users[1].1.clone(),
        space.id,
        users[0].0,
        users[1].0,
    )
}

async fn grant(app: &App, space: SpaceId, user: UserId, role: SpaceRole) {
    app.store
        .put_access_rule(&AccessRule {
            created_at: real_ms(),
            space_id: space,
            principal: Principal::User(user),
            role,
            galaxy_bound: false,
        })
        .await
        .unwrap();
}

/// Connects `user` to GitHub as the pages would.
async fn connect(
    app: &App,
    si: &StandIn,
    github: &model::Integration,
    user: UserId,
    account: &str,
) {
    si.with(|s| {
        s.account = Account {
            id: account.into(),
            name: format!("octo-{account}"),
        }
    });
    let session = format!("session-{account}");
    let (url, flow) = app.integrations.start(github, &session, real_ms()).unwrap();
    let back = si.authorize(&url);
    let query = back.split_once('?').unwrap().1;
    let pairs: std::collections::BTreeMap<String, String> = query
        .split('&')
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| (k.to_owned(), standin::decode(v)))
        .collect();
    let (reference, _) = app
        .integrations
        .callback(
            github,
            Some(&flow),
            &session,
            user,
            Some(&pairs["code"]),
            Some(&pairs["state"]),
            real_ms(),
        )
        .await
        .unwrap();
    app.integrations
        .confirm(&reference, user, &session, github, real_ms())
        .await
        .unwrap();
}

fn code(reply: &Reply) -> String {
    reply.json()["code"]
        .as_str()
        .unwrap_or_else(|| panic!("no code in {}", reply.text()))
        .to_owned()
}

impl World {
    fn first() -> World {
        start(Arc::new(Place::new()), true, None)
    }

    /// Stops this Hub; what the next one takes over.
    fn stop(self) -> (Arc<Place>, Carry) {
        let carry = Carry {
            admin: self.admin.clone(),
            carl: self.carl.clone(),
            dora: self.dora.clone(),
            space: self.space,
            carl_id: self.carl_id,
            dora_id: self.dora_id,
            wall: openseat_dispatch::Clock::wall_ms(&*self.clock),
        };
        let place = Arc::clone(&self.place);
        drop(self);
        (place, carry)
    }

    fn si(&self) -> &StandIn {
        &self.place.si
    }

    fn api(&self, token: &str, method: &str, path: &str, json: Option<&str>) -> Reply {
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

    fn set_source(&self, token: &str, follow: bool) -> Reply {
        let body = serde_json::json!({
            "integration": "github",
            "repository": REPOSITORY,
            "ref": "main",
            "follow": follow,
        });
        self.api(
            token,
            "PUT",
            &format!("/api/v1/spaces/{SPACE}/source"),
            Some(&body.to_string()),
        )
    }

    /// Sets the source with `--follow` as `token`, and lets the follower
    /// learn of it.
    fn follow(&self, token: &str) {
        let reply = self.set_source(token, true);
        assert_eq!(reply.status, 200, "{}", reply.text());
        assert_eq!(reply.json()["follow"], true);
        self.look();
    }

    fn source(&self) -> serde_json::Value {
        let reply = self.api(
            &self.admin,
            "GET",
            &format!("/api/v1/spaces/{SPACE}/source"),
            None,
        );
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()
    }

    /// Makes a commit of `files` and moves `main` to it.
    fn push(&self, seed: &str, project: &str) -> String {
        self.push_files(
            seed,
            &[
                ("openseat.toml", project.as_bytes()),
                ("main.sh", b"#!/bin/bash\necho hello\n"),
            ],
        )
    }

    fn push_files(&self, seed: &str, files: &[(&str, &[u8])]) -> String {
        let commit = sha(seed);
        let archive = tarball(&format!("acme-reports-{}", &commit[..7]), files);
        self.si().with(|s| {
            s.archives.insert(commit.clone(), archive);
            s.branches
                .insert((REPOSITORY.into(), "main".into()), commit.clone());
        });
        commit
    }

    fn point_at(&self, commit: &str) {
        self.si().with(|s| {
            s.branches
                .insert((REPOSITORY.into(), "main".into()), commit.to_owned())
        });
    }

    /// One look at the followed sources, without moving the clock, and
    /// the fetches it started.
    fn look(&self) {
        self.runtime.block_on(async {
            self.app.deployer.tick_follow().await.unwrap();
            self.app.deployer.follow_work_done().await;
        });
    }

    /// The `openseat` CLI as the holder of `token`.
    fn cli(&self, token: &str, args: &[&str]) -> Ran {
        let config = self.place.dir.path().join("cli");
        std::fs::create_dir_all(&config).unwrap();
        let mut command = cli_command(&config, args);
        command
            .env("OPENSEAT_SERVER", format!("http://localhost:{}", self.port))
            .env("OPENSEAT_TOKEN", token);
        common::run(command, None)
    }

    /// Waits until the stand-in SMTP server has `count` mails.
    fn mails(&self, count: usize) -> Vec<smtp::Received> {
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.place.smtp.mails().len() < count {
            assert!(
                Instant::now() < deadline,
                "{} mails, not {count}",
                self.place.smtp.mails().len()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        let mails = self.place.smtp.mails();
        assert_eq!(mails.len(), count);
        mails
    }

    /// One polling interval later, the look of that moment.
    fn poll(&self) {
        self.clock.forward(INTERVAL_MS);
        self.look();
    }

    fn deployments(&self) -> Vec<model::Deployment> {
        self.runtime
            .block_on(self.app.store.list_deployments(self.space, None, 100))
            .unwrap()
    }

    /// Waits until the space has `n` deployments and all have ended.
    fn ended(&self, n: usize) -> Vec<model::Deployment> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let all = self.deployments();
            if all.len() == n && all.iter().all(|d| d.state.is_terminal()) {
                return all;
            }
            assert!(
                Instant::now() < deadline,
                "{} deployments, wanted {n} ended: {all:?}",
                all.len()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn active_version(&self) -> Option<i64> {
        self.runtime.block_on(async {
            let space = self.app.store.space(self.space).await.unwrap().unwrap();
            match space.active_version_id {
                Some(id) => Some(self.app.store.version(id).await.unwrap().unwrap().number),
                None => None,
            }
        })
    }

    /// The space's events of a kind, waiting a moment for the writer.
    fn events(&self, kind: &str, at_least: usize) -> Vec<openseat_types::event::Event> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let found: Vec<_> = self
                .runtime
                .block_on(self.app.store.list_events(Some(self.space), None, 10_000))
                .unwrap()
                .into_iter()
                .filter(|e| e.kind == kind)
                .collect();
            if found.len() >= at_least || Instant::now() >= deadline {
                return found;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Asserts that following stopped with `reason`, that nothing was
    /// asked of the stand-in by the poll that stopped it or after, and
    /// that the active version stayed.
    fn stops(&self, reason: &str, stopped_before: usize) {
        let asked = self.si().ref_lookups();
        let version = self.active_version();
        self.poll();
        let source = self.source();
        assert_eq!(source["follow"], false, "{source}");
        assert_eq!(source["stopped_reason"], reason, "{source}");
        let stopped = self.events("source.follow_stopped", stopped_before + 1);
        assert_eq!(stopped.len(), stopped_before + 1);
        assert_eq!(stopped[0].detail["reason"], reason);
        self.poll();
        assert_eq!(self.si().ref_lookups(), asked, "{reason}");
        assert_eq!(self.active_version(), version);
    }
}

// ---------------------------------------------------------------- G-5 ----

#[test]
fn g5_a_moved_branch_is_deployed_as_the_source_owner_within_one_interval() {
    let w = World::first();
    let first = w.push("a", &project(Some("0 7 * * *")));
    // `openseat source set --follow`.
    let set = w.cli(
        &w.carl,
        &[
            "source",
            "set",
            "--space",
            SPACE,
            "--integration",
            "github",
            "--repository",
            REPOSITORY,
            "--ref",
            "main",
            "--follow",
        ],
    );
    assert_eq!(set.code, 0, "{}", set.all());
    assert!(
        set.stdout
            .contains("follows:     yes, deploying as carl when the ref moves"),
        "{}",
        set.stdout
    );
    assert_eq!(w.source()["follow"], true);
    w.look();
    w.poll();
    let all = w.ended(1);
    assert_eq!(all[0].state, model::DeploymentState::Succeeded);
    assert_eq!(all[0].user_id, w.carl_id);
    assert_eq!(
        all[0].trigger,
        openseat_types::api::deployments::DeploymentTrigger::Follow
    );

    let versions = w.api(
        &w.admin,
        "GET",
        &format!("/api/v1/spaces/{SPACE}/versions"),
        None,
    );
    assert_eq!(versions.status, 200, "{}", versions.text());
    let newest = &versions.json()["items"][0];
    assert_eq!(newest["trigger"], "follow");
    assert_eq!(newest["source"]["commit"], first.as_str());
    // `openseat versions`: the commit and what deployed it.
    let listed = w.cli(&w.carl, &["versions", "--space", SPACE]);
    assert_eq!(listed.code, 0, "{}", listed.all());
    let mut lines = listed.stdout.lines();
    let header: Vec<&str> = lines.next().unwrap().split_whitespace().collect();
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
    // The last three cells: the commit, what deployed it, and the
    // backend the version was built on.
    let row: Vec<&str> = lines.next().unwrap().split_whitespace().collect();
    assert_eq!(row[0], "1");
    assert_eq!(row[row.len() - 3], first.as_str());
    assert_eq!(row[row.len() - 2], "follow");
    assert_eq!(
        Some(row[row.len() - 1]),
        versions.json()["items"][0]["backend"].as_str(),
        "{}",
        listed.stdout
    );
    let deployments = w.api(
        &w.admin,
        "GET",
        &format!("/api/v1/spaces/{SPACE}/deployments"),
        None,
    );
    let newest = &deployments.json()["items"][0];
    assert_eq!(newest["trigger"], "follow", "{newest}");
    assert_eq!(newest["user"], "carl");

    // The same commit is not deployed again.
    w.poll();
    w.poll();
    assert_eq!(w.deployments().len(), 1);

    // G-6: a followed deployment that removes the schedule says so, with
    // the source owner as the actor.
    let second = w.push("b", &project(None));
    w.poll();
    w.ended(2);
    let changed = w.events("schedule.changed", 2);
    let removed = changed
        .iter()
        .find(|e| e.detail["new"].is_null())
        .expect("the schedule was removed");
    assert_eq!(removed.actor_id, Some(w.carl_id));
    assert_eq!(w.source()["tried_commit"], second.as_str());

    // Another person sets the source without `--follow`: no more polls.
    let reply = w.set_source(&w.admin, false);
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.json()["follow"], false);
    let asked = w.si().ref_lookups();
    w.push("c", &project(None));
    w.poll();
    w.poll();
    assert_eq!(w.si().ref_lookups(), asked);
    assert_eq!(w.deployments().len(), 2);
}

#[test]
fn g5_turning_following_on_needs_a_recent_sign_in_in_person() {
    let w = World::first();
    let made = w.api(
        &w.carl,
        "POST",
        "/api/v1/tokens",
        Some(r#"{"label": "ci", "scopes": ["deploy"]}"#),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let automation = made.json()["value"].as_str().unwrap().to_owned();
    let refused = w.set_source(&automation, true);
    assert_eq!(refused.status, 403, "{}", refused.text());
    assert_eq!(code(&refused), "auth.recent_signin_required");
    // Without following, the same token is refused too: a source is set
    // only after a sign-in in person (stage 2b).
    assert_eq!(w.set_source(&automation, false).status, 403);
}

#[test]
fn g5_following_stops_when_the_source_owner_may_no_longer_deploy() {
    let w = World::first();
    let good = w.push("a", &project(None));
    w.follow(&w.carl);
    w.poll();
    w.ended(1);
    let mut stopped = 0;

    // Disconnected.
    w.push("b", &project(None));
    let reply = w.api(
        &w.carl,
        "DELETE",
        "/api/v1/users/me/connections/github",
        None,
    );
    assert!(reply.status < 300, "{}", reply.text());
    w.stops("connection_missing", stopped);
    stopped += 1;
    let show = w.api(
        &w.carl,
        "GET",
        &format!("/api/v1/spaces/{SPACE}/source"),
        None,
    );
    assert_eq!(show.json()["stopped_reason"], "connection_missing");

    // Made a viewer, then removed from the space: the follower is dora.
    w.point_at(&good);
    w.follow(&w.dora);
    w.push("c", &project(None));
    w.runtime
        .block_on(grant(&w.app, w.space, w.dora_id, SpaceRole::Viewer));
    w.stops("owner_lost_access", stopped);
    stopped += 1;

    w.runtime
        .block_on(grant(&w.app, w.space, w.dora_id, SpaceRole::Collaborator));
    w.point_at(&good);
    w.follow(&w.dora);
    w.push("d", &project(None));
    w.runtime
        .block_on(
            w.app
                .store
                .delete_access_rule(w.space, Principal::User(w.dora_id)),
        )
        .unwrap();
    w.stops("owner_lost_access", stopped);
    stopped += 1;

    // Disabled.
    w.runtime
        .block_on(grant(&w.app, w.space, w.dora_id, SpaceRole::Collaborator));
    w.point_at(&good);
    w.follow(&w.dora);
    w.push("e", &project(None));
    w.runtime.block_on(async {
        let mut dora = w.app.store.user(w.dora_id).await.unwrap().unwrap();
        dora.disabled = true;
        w.app.store.update_user(&dora).await.unwrap();
    });
    w.stops("owner_lost_access", stopped);
    stopped += 1;

    // Not signed in for longer than `sources.follow_max_idle`.
    w.point_at(&good);
    w.follow(&w.admin);
    w.push("f", &project(None));
    w.clock.forward(DAY_MS);
    w.stops("owner_inactive", stopped);
    assert_eq!(w.deployments().len(), 1);
}

#[test]
fn g5_a_commit_that_fails_is_not_tried_again_and_a_failed_download_three_times() {
    let w = World::first();
    let broken = w.push("broken", "schema_version = 1\n[space\n");
    w.follow(&w.carl);
    w.poll();
    let all = w.ended(1);
    assert_eq!(all[0].state, model::DeploymentState::Failed);
    let failed = w.events("source.follow_failed", 1);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].detail["commit"], broken.as_str());
    assert_eq!(failed[0].detail["tried_again"], false);
    assert_eq!(w.source()["tried_given_up"], true);
    // The source owner hears of it, once.
    let mails = w.mails(1);
    assert_eq!(mails[0].to, ["carl@example.com"]);
    let subject = mails[0].header("Subject").unwrap();
    assert!(
        subject.contains(&format!("commit {} was not deployed", &broken[..12])),
        "{subject}"
    );
    assert!(mails[0].body().contains(&broken), "{}", mails[0].body());
    w.poll();
    w.poll();
    assert_eq!(w.deployments().len(), 1);

    // The branch moves again: deployed.
    w.push("good", &project(None));
    w.poll();
    assert_eq!(w.ended(2)[0].state, model::DeploymentState::Succeeded);

    // A download the stand-in cannot serve: three tries in all.
    w.si().with(|s| s.downloads_unavailable = true);
    let next = w.push("unserved", &project(None));
    for tries in 1..=3 {
        w.poll();
        let source = w.source();
        assert_eq!(source["tried_commit"], next.as_str());
        assert_eq!(source["tries"], tries);
    }
    let downloads = |w: &World| {
        w.si()
            .requests()
            .iter()
            .filter(|r| r.target.contains(&format!("/codeload/{next}")))
            .count()
    };
    assert_eq!(downloads(&w), 3);
    w.poll();
    w.poll();
    assert_eq!(downloads(&w), 3);
    assert_eq!(w.source()["tried_given_up"], true);
    assert_eq!(w.deployments().len(), 2);
    assert!(w.source()["follow"] == true);
    let mails = w.mails(2);
    assert!(mails[1].body().contains(&next), "{}", mails[1].body());
}

#[test]
fn g5_a_refusal_holds_the_connection_back_and_an_absent_ref_is_reported_once() {
    let w = World::first();
    w.push("a", &project(None));
    w.follow(&w.carl);

    // `Retry-After: 600`: nothing for 600 seconds.
    w.si().with(|s| s.refuse_refs = Some((429, Some(600))));
    w.poll();
    let asked = w.si().ref_lookups();
    assert_eq!(asked, 1);
    for _ in 0..9 {
        w.poll();
    }
    assert_eq!(w.si().ref_lookups(), asked);

    // Asked again after 600 seconds, and refused without the header: an
    // hour.
    w.si().with(|s| s.refuse_refs = Some((403, None)));
    w.poll();
    let asked = w.si().ref_lookups();
    assert_eq!(asked, 2);
    for _ in 0..59 {
        w.poll();
    }
    assert_eq!(w.si().ref_lookups(), asked);
    w.si().with(|s| s.refuse_refs = None);
    w.poll();
    assert_eq!(w.si().ref_lookups(), asked + 1);
    w.ended(1);

    // "Not found" for an hour: one event, and following stays on.
    w.si().with(|s| s.branches.clear());
    for _ in 0..62 {
        w.poll();
    }
    assert_eq!(w.events("source.unreachable", 1).len(), 1);
    w.poll();
    w.poll();
    assert_eq!(w.events("source.unreachable", 2).len(), 1);
    assert_eq!(w.source()["follow"], true);

    // A token the service no longer takes (`401`): following stops.
    w.si().with(|s| s.refuse_refs = Some((401, None)));
    w.poll();
    let source = w.source();
    assert_eq!(source["follow"], false, "{source}");
    assert_eq!(source["stopped_reason"], "connection_missing");
}

#[test]
fn g5_with_following_off_nothing_is_polled_or_stopped_until_it_is_on_again() {
    let first = World::first();
    first.push("a", &project(None));
    first.follow(&first.carl);
    let (place, carry) = first.stop();
    let off = start(Arc::clone(&place), false, Some(carry));
    // Nothing is polled, nothing stopped, even with the owner removed.
    off.runtime
        .block_on(
            off.app
                .store
                .delete_access_rule(off.space, Principal::User(off.carl_id)),
        )
        .unwrap();
    let asked = off.si().ref_lookups();
    off.poll();
    off.poll();
    assert_eq!(off.si().ref_lookups(), asked);
    assert_eq!(off.source()["follow"], true);
    // And it cannot be turned on.
    let carl = off.runtime.block_on(sign_in(&off.app, "carl"));
    off.runtime.block_on(grant(
        &off.app,
        off.space,
        off.carl_id,
        SpaceRole::Collaborator,
    ));
    let refused = off.set_source(&carl, true);
    assert_eq!(refused.status, 409, "{}", refused.text());
    assert_eq!(code(&refused), "source.follow_disabled");

    // On again: polled.
    let (place, carry) = off.stop();
    let on = start(place, true, Some(carry));
    on.look();
    on.poll();
    assert_eq!(on.si().ref_lookups(), asked + 1);
    assert_eq!(on.ended(1)[0].state, model::DeploymentState::Succeeded);
}

// ---------------------------------------------------------------- G-6 ----

#[test]
fn g6_following_and_the_owners_token_are_never_combined() {
    let w = World::first();
    w.push("a", &project(None));
    w.follow(&w.carl);
    let space = w.api(&w.admin, "GET", &format!("/api/v1/spaces/{SPACE}"), None);
    let state = space.json()["owner_approval"]["current_state"]
        .as_str()
        .unwrap()
        .to_owned();
    let attach = |state: &str| {
        w.api(
            &w.admin,
            "PUT",
            &format!("/api/v1/spaces/{SPACE}/integrations/github"),
            Some(&serde_json::json!({ "as": "owner", "state": state }).to_string()),
        )
    };
    let refused = attach(&state);
    assert_eq!(refused.status, 409, "{}", refused.text());
    assert_eq!(code(&refused), "source.follow_owner_integration");

    // Unfollowed with `openseat source unfollow` by another collaborator,
    // it can be attached; then following is refused.
    let off = w.cli(&w.dora, &["source", "unfollow", "--space", SPACE]);
    assert_eq!(off.code, 0, "{}", off.all());
    assert!(
        off.stdout
            .contains(&format!("Space `{SPACE}` does not follow its source now.")),
        "{}",
        off.stdout
    );
    assert_eq!(w.source()["stopped_reason"], "unfollowed");
    let attached = attach(&state);
    assert_eq!(attached.status, 200, "{}", attached.text());
    let refused = w.set_source(&w.carl, true);
    assert_eq!(refused.status, 409, "{}", refused.text());
    assert_eq!(code(&refused), "source.follow_owner_integration");
}

#[test]
fn g6_a_rollback_or_an_upload_stops_following() {
    let w = World::first();
    w.push("a", &project(None));
    w.follow(&w.carl);
    w.poll();
    w.ended(1);
    w.push("b", &project(Some("0 8 * * *")));
    w.poll();
    w.ended(2);
    assert_eq!(w.active_version(), Some(2));

    let rollback = w.api(
        &w.admin,
        "POST",
        &format!("/api/v1/spaces/{SPACE}/versions/1/activate"),
        Some("{}"),
    );
    assert_eq!(rollback.status, 202, "{}", rollback.text());
    let source = w.source();
    assert_eq!(source["follow"], false);
    assert_eq!(source["stopped_reason"], "superseded");
    w.push("c", &project(None));
    w.poll();
    w.poll();
    assert_eq!(w.deployments().len(), 2);

    // An upload, deployed by a person.
    w.follow(&w.carl);
    let dir = w.place.dir.path().join("upload");
    write_project(&dir);
    let config = w.place.dir.path().join("cli");
    std::fs::create_dir_all(&config).unwrap();
    let mut command = common::cli_command(&config, &["deploy"]);
    command
        .current_dir(&dir)
        .env("OPENSEAT_SERVER", format!("http://localhost:{}", w.port))
        .env("OPENSEAT_TOKEN", &w.admin);
    let ran = common::run(command, None);
    assert_eq!(ran.code, 0, "{}", ran.all());
    let source = w.source();
    assert_eq!(source["follow"], false);
    assert_eq!(source["stopped_reason"], "superseded");
    let deployed = w.deployments().len();
    w.push("d", &project(None));
    w.poll();
    w.poll();
    assert_eq!(w.deployments().len(), deployed);
}

fn write_project(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("openseat.toml"), project(None)).unwrap();
    std::fs::write(dir.join("main.sh"), "#!/bin/bash\necho uploaded\n").unwrap();
}

// ---------------------------------------------- finished programs (RS6) ----

/// A finished program on a followed branch is judged at every push by what
/// the person who turned following on may do then (RS-38). Following goes on
/// after a refusal: the next push that is allowed is deployed.
#[test]
fn a_followed_program_is_judged_at_every_push() {
    let w = start(Arc::new(Place::of("script-rust")), true, None);
    let made = w.api(
        &w.admin,
        "POST",
        "/api/v1/roles",
        Some(
            r#"{"kind":"space","name":"binary-deployer",
                "permissions":["space.open","space.deploy","space.deploy_binary"]}"#,
        ),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let uploads = SpaceRole::parse(made.json()["key"].as_str().unwrap()).unwrap();
    let is_now = |role: SpaceRole| w.runtime.block_on(grant(&w.app, w.space, w.carl_id, role));
    let project = common::finished_project_file(SPACE, "script-rust");
    let push = |seed: &str| {
        let program = common::finished_program(seed);
        let files = [
            ("openseat.toml", project.as_bytes()),
            (common::FINISHED, &program[..]),
        ];
        let commit = w.push_files(seed, &files);
        (commit, common::sha256(&program))
    };
    let newest = |n: usize| {
        let all = w.ended(n);
        let newest = all.iter().max_by_key(|d| d.created_at).unwrap();
        assert_eq!(newest.user_id, w.carl_id);
        newest.clone()
    };

    is_now(uploads);
    w.follow(&w.carl);
    let (_, program) = push("a");
    w.poll();
    assert_eq!(newest(1).state, model::DeploymentState::Succeeded);
    assert_eq!(w.active_version(), Some(1));
    let deployed = w.events("binary.deployed", 1);
    assert_eq!(deployed[0].detail["sha256"], program.as_str());
    assert_eq!(deployed[0].actor_id, Some(w.carl_id));

    // Carl still may deploy, but no longer a program he brings.
    is_now(SpaceRole::Collaborator);
    let (refused, _) = push("b");
    w.poll();
    let ended = newest(2);
    assert_eq!(ended.state, model::DeploymentState::Failed);
    assert_eq!(
        ended.error_code,
        Some(openseat_types::error::ErrorCode::BinaryNotAllowed)
    );
    assert_eq!(w.active_version(), Some(1));
    assert_eq!(w.events("binary.refused", 1).len(), 1);
    let source = w.source();
    assert_eq!(source["follow"], true, "{source}");
    assert_eq!(source["tried_commit"], refused.as_str(), "{source}");
    // The refused commit is not tried again.
    w.poll();
    assert_eq!(w.deployments().len(), 2);

    // He may again: the next push is deployed.
    is_now(uploads);
    push("c");
    w.poll();
    assert_eq!(newest(3).state, model::DeploymentState::Succeeded);
    assert_eq!(w.active_version(), Some(2));
}
