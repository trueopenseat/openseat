//! Dashboard reviews of the strong kind, proved at a provider (DB-30, tests
//! owed by DB-24): the round trip through the test OpenID Connect provider
//! that runs inside this process.
//!
//! The Hub is the real one behind its real listener; the clock it goes by
//! can be moved. The dashboard is on, `ada` owns the space `report` and
//! signs in at the provider, which is set to ask again (`fresh_sign_in`).
//! The browser is made of the cookies a test keeps.

mod common;
#[path = "common/idp.rs"]
mod idp;

use common::{Jar, Reply, http};
use idp::{CLIENT_SECRET, Idp, Person};
use openseat_auth::Clock;
use openseat_auth::dashboard::challenge_of;
use openseat_hub::state::App;
use openseat_hub::{listener, startup};
use openseat_store::model::{self, Owner, ServerRole};
use openseat_store::repo::{SpaceRepo, UserRepo};
use openseat_types::config::HubConfig;
use openseat_types::id::{SpaceId, SpaceName};
use openseat_types::project::Visibility;
use openseat_types::settings::SpaceSettings;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MINUTE: i64 = 60_000;

/// The clock of the Hub, moved forward by what a test adds.
#[derive(Default)]
struct MovedClock(AtomicI64);

impl Clock for MovedClock {
    fn now(&self) -> i64 {
        let real = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        real + self.0.load(Ordering::Relaxed)
    }
}

fn config(dir: &Path, port: u16, issuer: &str, fresh: bool) -> String {
    let fresh = if fresh { "fresh_sign_in = true\n" } else { "" };
    format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:{port}\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
         [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\n\
         [safeguards]\nallow_unprotected = true\n\
         [dashboard]\nenabled = true\nhost = \"dash.test\"\n\
         [auth]\n\
         [[auth.providers]]\nid = \"corp\"\nname = \"Example Corp\"\ntype = \"oidc\"\n{fresh}\
         issuer = \"{issuer}\"\nclient_id = \"{client}\"\nclient_secret_file = \"{0}/client-secret\"\n\
         create_accounts = [\"data-team\"]\n\
         {database}",
        dir.display(),
        database = openseat_store::testing_postgres::database_table_for(dir),
        client = idp::CLIENT_ID,
    )
}

/// A Hub that can be stopped and started again on the same data and port.
struct Booted {
    runtime: tokio::runtime::Runtime,
    app: Arc<App>,
    _stop: tokio::sync::watch::Sender<bool>,
}

fn boot(text: &str, port: u16, clock: Arc<MovedClock>) -> Booted {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let held = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    held.set_nonblocking(true).unwrap();
    let parsed = HubConfig::parse(text).unwrap_or_else(|e| panic!("{e}\n{text}"));
    listener::install_crypto_provider();
    let app = runtime
        .block_on(startup::build_with_clock(parsed, None, clock))
        .unwrap();
    let (stop, stopping) = tokio::sync::watch::channel(false);
    let server = startup::server(&app);
    runtime.spawn(async move {
        let tcp = tokio::net::TcpListener::from_std(held).unwrap();
        listener::serve(server, tcp, None, stopping, Duration::from_secs(1)).await;
    });
    for _ in 0..200 {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return Booted {
                runtime,
                app,
                _stop: stop,
            };
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("the Hub does not listen");
}

struct World {
    // Dropped first: the Hub, then the provider.
    hub: std::sync::Mutex<Option<Arc<Booted>>>,
    idp: Idp,
    idp_runtime: tokio::runtime::Runtime,
    dir: tempfile::TempDir,
    port: u16,
    clock: Arc<MovedClock>,
    space: SpaceId,
}

impl World {
    fn start() -> World {
        let idp_runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let idp = Idp::start(&idp_runtime);
        idp.person(Person::new("sub-ada", 1001, "ada", &["data-team"]));
        idp.person(Person::new("sub-bob", 1002, "bob", &["data-team"]));
        let dir = tempfile::Builder::new()
            .prefix("osh")
            .tempdir_in("/tmp")
            .unwrap();
        let secret = dir.path().join("client-secret");
        std::fs::write(&secret, format!("{CLIENT_SECRET}\n")).unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        // A port found free; the Hub is started on it again after a restart.
        let port = {
            let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            probe.local_addr().unwrap().port()
        };
        let clock = Arc::new(MovedClock::default());
        let text = config(dir.path(), port, &idp.issuer(), true);
        let hub = boot(&text, port, clock.clone());
        let mut world = World {
            hub: std::sync::Mutex::new(Some(Arc::new(hub))),
            idp,
            idp_runtime,
            dir,
            port,
            clock,
            space: SpaceId::new(),
        };
        // Ada and bob have accounts (a first sign-in makes each); ada is a
        // publisher and owns the space `report`.
        world.browser().sign_in("sub-ada");
        world.browser().sign_in("sub-bob");
        world.space = world.add_space();
        world
    }

    fn booted(&self) -> Arc<Booted> {
        self.hub.lock().unwrap().clone().expect("the Hub runs")
    }

    fn app(&self) -> Arc<App> {
        self.booted().app.clone()
    }

    fn block_on<F: std::future::Future>(&self, f: F) -> F::Output {
        self.booted().runtime.block_on(f)
    }

    /// The Hub is stopped and started again, on its data, with the
    /// provider set to ask again or not.
    fn restart(&self, fresh: bool) {
        *self.hub.lock().unwrap() = None;
        let text = config(self.dir.path(), self.port, &self.idp.issuer(), fresh);
        let hub = boot(&text, self.port, self.clock.clone());
        *self.hub.lock().unwrap() = Some(Arc::new(hub));
    }

    fn add_space(&self) -> SpaceId {
        self.block_on(async {
            let mut ada = self.app().store.user_by_name("ada").await.unwrap().unwrap();
            ada.role = ServerRole::Publisher;
            self.app().store.update_user(&ada).await.unwrap();
            let ada = self.app().store.user_by_name("ada").await.unwrap().unwrap();
            let space = model::Space {
                id: SpaceId::new(),
                created_at: 1_700_000_000_000,
                updated_at: 1_700_000_000_001,
                revision: 1,
                name: "report".parse::<SpaceName>().unwrap(),
                content_type: "fastapi".to_owned(),
                kind: model::SpaceKind::Service,
                title: None,
                external: None,
                owner: Owner::User(ada.id),
                visibility: Visibility::Private,
                settings: SpaceSettings::default(),
                active_version_id: None,
                secrets_revision: 0,
                node_id: "node-1".to_owned(),
                backend: None,
            };
            self.app().store.insert_space(&space).await.unwrap();
            space.id
        })
    }

    fn origin(&self) -> String {
        format!("http://localhost:{}", self.port)
    }

    fn host(&self) -> String {
        format!("localhost:{}", self.port)
    }

    fn browser(&self) -> Browser<'_> {
        Browser {
            world: self,
            jar: Jar::default(),
        }
    }

    /// The command the space is set to launch with.
    fn command(&self) -> Option<Vec<String>> {
        self.block_on(async {
            self.app()
                .store
                .space(self.space)
                .await
                .unwrap()
                .unwrap()
                .settings
                .launch
                .command
        })
    }

    fn events(&self) -> Vec<String> {
        self.block_on(async {
            use openseat_store::repo::EventRepo;
            self.app().events.flush().await;
            self.app()
                .store
                .list_events(None, None, 1000)
                .await
                .unwrap()
                .into_iter()
                .map(|e| e.kind)
                .collect()
        })
    }
}

impl Drop for World {
    fn drop(&mut self) {
        *self.hub.lock().unwrap() = None;
        let _ = &self.idp_runtime;
    }
}

/// What a browser does: it keeps the Hub host's cookies.
struct Browser<'a> {
    world: &'a World,
    jar: Jar,
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(name, value)| format!("{name}={}", openseat_types::api::encode_segment(value)))
        .collect::<Vec<_>>()
        .join("&")
}

impl Browser<'_> {
    fn request(&mut self, method: &str, path: &str, body: Option<&str>) -> Reply {
        let cookies = self.jar.header();
        let origin = self.world.origin();
        let mut headers: Vec<(&str, &str)> = Vec::new();
        if !cookies.is_empty() {
            headers.push(("Cookie", &cookies));
        }
        if body.is_some() {
            headers.push(("Origin", &origin));
            headers.push(("Sec-Fetch-Site", "same-origin"));
            headers.push(("Content-Type", "application/x-www-form-urlencoded"));
        }
        let reply = http(
            self.world.port,
            method,
            &self.world.host(),
            path,
            &headers,
            body.map(str::as_bytes),
        );
        self.jar.take(&reply);
        reply
    }

    fn get(&mut self, path: &str) -> Reply {
        self.request("GET", path, None)
    }

    fn post(&mut self, path: &str, pairs: &[(&str, &str)]) -> Reply {
        self.request("POST", path, Some(&form(pairs)))
    }

    /// Follows an address at the provider, where `sub` signs in; returns
    /// the path on the Hub the provider sends the browser back to.
    fn at_provider(&self, address: &str, sub: &str) -> String {
        let idp = &self.world.idp;
        let path = address
            .strip_prefix(&idp.issuer())
            .unwrap_or_else(|| panic!("{address} is not at the provider"));
        idp.next_user(sub);
        let reply = http(
            idp.port,
            "GET",
            &format!("127.0.0.1:{}", idp.port),
            path,
            &[],
            None,
        );
        assert_eq!(reply.status, 302, "{}", reply.text());
        let back = reply.header("location").unwrap();
        back.strip_prefix(&self.world.origin())
            .unwrap_or_else(|| panic!("the provider sends the browser to {back}"))
            .to_owned()
    }

    /// An ordinary sign-in at the provider as `sub`.
    fn sign_in(&mut self, sub: &str) {
        let begun = self.get("/auth/signin/corp?return=%2F");
        assert_eq!(begun.status, 302, "{}", begun.text());
        let address = begun.header("location").unwrap().to_owned();
        let callback = self.at_provider(&address, sub);
        let done = self.get(&callback);
        assert_eq!(done.status, 303, "{}", done.text());
    }

    /// A token of the dashboard for this browser's session.
    fn dashboard_token(&mut self) -> String {
        let secret = format!("{:0>43}", "secret-1");
        let path = format!(
            "/auth/dashboard?challenge={}&state=st",
            challenge_of(&secret)
        );
        let reply = self.get(&path);
        assert_eq!(reply.status, 302, "{}", reply.text());
        let at = reply.header("location").unwrap().to_owned();
        let code = at
            .split_once("code=")
            .unwrap()
            .1
            .split('&')
            .next()
            .unwrap()
            .to_owned();
        let origin = format!("http://dash.test:{}", self.world.port);
        let body = json!({ "code": code, "secret": secret }).to_string();
        let reply = http(
            self.world.port,
            "POST",
            &self.world.host(),
            "/api/v1/auth/dashboard-token",
            &[
                ("Origin", &origin),
                ("Sec-Fetch-Site", "same-site"),
                ("Content-Type", "application/json"),
            ],
            Some(body.as_bytes()),
        );
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()["token"].as_str().unwrap().to_owned()
    }

    /// Prepares a strong review that sets the launch command to `command`.
    fn prepare(&self, token: &str, command: &str) -> String {
        let origin = format!("http://dash.test:{}", self.world.port);
        let body = json!({
            "space": "report",
            "return_to": "/spaces/report",
            "changes": [{ "kind": "settings",
                          "settings": { "launch": { "command": ["sh", "-c", command] } } }]
        })
        .to_string();
        let reply = http(
            self.world.port,
            "POST",
            &self.world.host(),
            "/api/v1/reviews",
            &[
                ("Authorization", &format!("Bearer {token}")),
                ("Origin", &origin),
                ("Sec-Fetch-Site", "same-site"),
                ("Content-Type", "application/json"),
            ],
            Some(body.as_bytes()),
        );
        assert_eq!(reply.status, 201, "{}", reply.text());
        reply.json()["id"].as_str().unwrap().to_owned()
    }

    /// The button "Sign in again at my provider": the address at the
    /// provider the Hub sends the person to, with the flow cookie kept.
    fn begin_proof(&mut self, id: &str) -> String {
        let reply = self.post(&format!("/auth/review/{id}/prove"), &[]);
        assert_eq!(reply.status, 200, "{}", reply.text());
        let text = reply.text();
        let (_, rest) = text
            .split_once("<a class=\"choice\" href=\"")
            .unwrap_or_else(|| panic!("{text}"));
        rest.split_once('"').unwrap().0.replace("&amp;", "&")
    }

    /// The proof at the provider as `sub`, to its end: the Hub's answer to
    /// the provider's callback.
    fn prove(&mut self, id: &str, sub: &str) -> Reply {
        let address = self.begin_proof(id);
        let callback = self.at_provider(&address, sub);
        self.get(&callback)
    }

    fn page(&mut self, id: &str) -> Reply {
        self.get(&format!("/auth/review/{id}"))
    }

    /// The button of a strong review's page, with the name typed.
    fn agree(&mut self, id: &str, name: &str) -> Reply {
        self.post(&format!("/auth/review/{id}"), &[("confirm", name)])
    }

    fn cookie(&self, name: &str) -> String {
        self.jar
            .header()
            .split("; ")
            .find_map(|c| c.strip_prefix(&format!("{name}=")).map(str::to_owned))
            .unwrap_or_else(|| panic!("no cookie {name}"))
    }
}

/// Ada, signed in at the provider, and a token of the dashboard.
fn ada(world: &World) -> (Browser<'_>, String) {
    let mut browser = world.browser();
    browser.sign_in("sub-ada");
    let token = browser.dashboard_token();
    (browser, token)
}

fn refused_without_proof(reply: &Reply) {
    assert!(
        [401, 403].contains(&reply.status),
        "{} {}",
        reply.status,
        reply.text()
    );
}

#[test]
fn the_round_trip_at_the_provider_ends_on_the_reviews_page_and_the_change_is_made() {
    let world = World::start();
    let (mut browser, token) = ada(&world);
    let id = browser.prepare(&token, "id");
    // The page offers the way to the provider, and no name field yet.
    let page = browser.page(&id).text();
    assert!(page.contains("Sign in again at my provider"), "{page}");
    assert!(!page.contains("name=\"confirm\""), "{page}");
    // Without the proof the button does nothing.
    refused_without_proof(&browser.agree(&id, "report"));
    assert_eq!(world.command(), None);
    // The proof: the provider is asked to sign in again, and the browser
    // comes back to the review's own page.
    let back = browser.prove(&id, "sub-ada");
    assert_eq!(back.status, 303, "{}", back.text());
    assert_eq!(
        back.header("location").map(str::to_owned),
        Some(format!("/auth/review/{id}"))
    );
    assert_eq!(world.idp.asked("prompt").as_deref(), Some("login"));
    assert_eq!(world.idp.asked("max_age").as_deref(), Some("0"));
    let page = browser.page(&id).text();
    assert!(
        page.contains("You signed in again at your provider"),
        "{page}"
    );
    assert!(page.contains("name=\"confirm\""), "{page}");
    // The proof is not the agreement: the name is typed too.
    let wrong = browser.agree(&id, "other");
    assert_eq!(wrong.status, 400, "{}", wrong.text());
    assert_eq!(world.command(), None);
    let done = browser.agree(&id, "report");
    assert_eq!(done.status, 303, "{}", done.text());
    assert_eq!(
        world.command(),
        Some(vec!["sh".to_owned(), "-c".to_owned(), "id".to_owned()])
    );
    assert!(world.events().contains(&"review.proved".to_owned()));
}

#[test]
fn a_proof_for_one_review_is_refused_on_another() {
    let world = World::start();
    let (mut browser, token) = ada(&world);
    let a = browser.prepare(&token, "id");
    let b = browser.prepare(&token, "ls");
    assert_eq!(browser.prove(&a, "sub-ada").status, 303);
    // B has no proof of its own: its page still asks for one, and the
    // button refuses it.
    let page = browser.page(&b).text();
    assert!(page.contains("Sign in again at my provider"), "{page}");
    refused_without_proof(&browser.agree(&b, "report"));
    assert_eq!(world.command(), None);
    // A is made, and its proof is spent on it alone.
    assert_eq!(browser.agree(&a, "report").status, 303);
    assert_eq!(
        world.command(),
        Some(vec!["sh".to_owned(), "-c".to_owned(), "id".to_owned()])
    );
    refused_without_proof(&browser.agree(&b, "report"));
}

#[test]
fn a_callback_in_another_session_or_for_another_user_is_refused() {
    let world = World::start();
    let (mut browser, token) = ada(&world);
    let id = browser.prepare(&token, "id");
    // Another person signs in at the provider for this review.
    let address = browser.begin_proof(&id);
    let callback = browser.at_provider(&address, "sub-bob");
    let reply = browser.get(&callback);
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert!(reply.text().contains("someone else"), "{}", reply.text());
    refused_without_proof(&browser.agree(&id, "report"));

    // The same person, but the callback comes in another session of hers.
    let mut other = world.browser();
    other.sign_in("sub-ada");
    let address = browser.begin_proof(&id);
    let callback = browser.at_provider(&address, "sub-ada");
    let cookies = format!(
        "openseat_flow={}; openseat_session={}",
        browser.cookie("openseat_flow"),
        other.cookie("openseat_session")
    );
    let reply = http(
        world.port,
        "GET",
        &world.host(),
        &callback,
        &[("Cookie", &cookies)],
        None,
    );
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert!(reply.text().contains("another session"), "{}", reply.text());
    // Neither proved anything.
    refused_without_proof(&browser.agree(&id, "report"));
    assert_eq!(world.command(), None);
    // And the right one still can.
    assert_eq!(browser.prove(&id, "sub-ada").status, 303);
    assert_eq!(browser.agree(&id, "report").status, 303);
}

#[test]
fn a_sign_in_that_is_not_new_is_refused() {
    let world = World::start();
    let (mut browser, token) = ada(&world);
    let id = browser.prepare(&token, "id");
    // The provider answers with a sign-in that is ten minutes old.
    world.idp.signed_in_seconds_ago(Some(600));
    let reply = browser.prove(&id, "sub-ada");
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert!(reply.text().contains("auth.forbidden"), "{}", reply.text());
    world.idp.signed_in_seconds_ago(None);
    refused_without_proof(&browser.agree(&id, "report"));
    assert_eq!(world.command(), None);
    // A new one is accepted.
    assert_eq!(browser.prove(&id, "sub-ada").status, 303);
    assert_eq!(browser.agree(&id, "report").status, 303);
}

#[test]
fn the_proof_runs_out_after_five_minutes() {
    let world = World::start();
    let (mut browser, token) = ada(&world);
    let id = browser.prepare(&token, "id");
    assert_eq!(browser.prove(&id, "sub-ada").status, 303);
    // Within the five minutes the page asks only for the name.
    world.clock.0.fetch_add(MINUTE, Ordering::Relaxed);
    assert!(browser.page(&id).text().contains("name=\"confirm\""));
    // After them the proof is no proof (the review's own time is the same
    // five minutes, from earlier: the proof is checked first).
    world.clock.0.fetch_add(5 * MINUTE, Ordering::Relaxed);
    let reply = browser.agree(&id, "report");
    refused_without_proof(&reply);
    assert!(
        reply.text().contains("within five minutes"),
        "{}",
        reply.text()
    );
    assert_eq!(world.command(), None);
}

#[test]
fn a_provider_turned_off_between_the_start_and_the_return_proves_nothing() {
    let world = World::start();
    let (mut browser, token) = ada(&world);
    let id = browser.prepare(&token, "id");
    let address = browser.begin_proof(&id);
    // The operator takes `fresh_sign_in` off and starts the Hub again.
    world.restart(false);
    let callback = browser.at_provider(&address, "sub-ada");
    let reply = browser.get(&callback);
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert!(reply.text().contains("fresh_sign_in"), "{}", reply.text());
    refused_without_proof(&browser.agree(&id, "report"));
    assert_eq!(world.command(), None);
}
