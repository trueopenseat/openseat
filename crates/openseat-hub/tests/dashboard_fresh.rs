//! Dashboard piece D4a: an administrator's fresh sign-in at a provider, for
//! the dashboard's reads of users and groups (design `dashboard.md`, §4,
//! C7; decisions DB-18, DB-24): the round trip through the test OpenID
//! Connect provider that runs inside this process.
//!
//! The Hub is the real one behind its real listener. `ada` is an
//! administrator and signs in at the provider; that ordinary sign-in proves
//! nothing, so her dashboard's token reads no user until she has signed in
//! again at the provider, which is set to ask again (`fresh_sign_in`). The
//! browser is made of the cookies a test keeps.

mod common;
#[path = "common/idp.rs"]
mod idp;

use common::{Jar, Reply, http};
use idp::{CLIENT_SECRET, Idp, Person};
use openseat_auth::dashboard::challenge_of;
use openseat_hub::state::App;
use openseat_hub::{listener, startup};
use openseat_store::model::ServerRole;
use openseat_store::repo::UserRepo;
use openseat_types::config::HubConfig;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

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

struct World {
    // Dropped first: the Hub, then the provider.
    runtime: tokio::runtime::Runtime,
    app: Arc<App>,
    _stop: tokio::sync::watch::Sender<bool>,
    idp: Idp,
    _idp_runtime: tokio::runtime::Runtime,
    _dir: tempfile::TempDir,
    port: u16,
}

impl World {
    fn start(fresh: bool) -> World {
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
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let held = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        held.set_nonblocking(true).unwrap();
        let port = held.local_addr().unwrap().port();
        let text = config(dir.path(), port, &idp.issuer(), fresh);
        let parsed = HubConfig::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        listener::install_crypto_provider();
        let app = runtime.block_on(startup::build(parsed, None)).unwrap();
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
        let world = World {
            runtime,
            app,
            _stop: stop,
            idp,
            _idp_runtime: idp_runtime,
            _dir: dir,
            port,
        };
        // A first sign-in makes each account; ada is an administrator.
        world.browser().sign_in("sub-ada");
        world.browser().sign_in("sub-bob");
        world.runtime.block_on(async {
            let mut ada = world.app.store.user_by_name("ada").await.unwrap().unwrap();
            ada.role = ServerRole::Admin;
            world.app.store.update_user(&ada).await.unwrap();
        });
        world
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

    fn events(&self) -> Vec<String> {
        self.runtime.block_on(async {
            use openseat_store::repo::EventRepo;
            self.app.events.flush().await;
            self.app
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

/// What a browser does: it keeps the Hub host's cookies.
struct Browser<'a> {
    world: &'a World,
    jar: Jar,
}

fn secret() -> String {
    format!("{:0>43}", "secret-1")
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

    /// An ordinary sign-in at the provider as `sub`: it proves nothing.
    fn sign_in(&mut self, sub: &str) {
        let begun = self.get("/auth/signin/corp?return=%2F");
        assert_eq!(begun.status, 302, "{}", begun.text());
        let address = begun.header("location").unwrap().to_owned();
        let callback = self.at_provider(&address, sub);
        let done = self.get(&callback);
        assert_eq!(done.status, 303, "{}", done.text());
    }

    /// A token of the dashboard for this browser's session: its call to the
    /// Hub's step and its exchange.
    fn dashboard_token(&mut self, state: &str) -> String {
        let secret = secret();
        let path = format!(
            "/auth/dashboard?challenge={}&state={state}",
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

    fn users(&self, token: &str) -> Reply {
        let origin = format!("http://dash.test:{}", self.world.port);
        http(
            self.world.port,
            "GET",
            &self.world.host(),
            "/api/v1/users",
            &[
                ("Authorization", &format!("Bearer {token}")),
                ("Origin", &origin),
                ("Sec-Fetch-Site", "same-site"),
            ],
            None,
        )
    }

    fn fresh_path(&self) -> String {
        format!(
            "/auth/dashboard/fresh?challenge={}&state=abc",
            challenge_of(&secret())
        )
    }

    /// The button "Sign in again at my provider": the address at the
    /// provider the Hub sends the person to, with the flow cookie kept.
    fn begin_proof(&mut self) -> String {
        let page = self.get(&self.fresh_path());
        assert_eq!(page.status, 200, "{}", page.text());
        assert!(page.text().contains("Sign in again at my provider"));
        let reply = self.post(
            "/auth/dashboard/fresh",
            &[("challenge", &challenge_of(&secret())), ("state", "abc")],
        );
        assert_eq!(reply.status, 200, "{}", reply.text());
        let text = reply.text();
        let (_, rest) = text
            .split_once("<a class=\"choice\" href=\"")
            .unwrap_or_else(|| panic!("{text}"));
        rest.split_once('"').unwrap().0.replace("&amp;", "&")
    }

    /// The proof at the provider as `sub`, to its end: the Hub's answer to
    /// the provider's callback.
    fn prove(&mut self, sub: &str) -> Reply {
        let address = self.begin_proof();
        let callback = self.at_provider(&address, sub);
        self.get(&callback)
    }

    fn cookie(&self, name: &str) -> String {
        self.jar
            .header()
            .split("; ")
            .find_map(|c| c.strip_prefix(&format!("{name}=")).map(str::to_owned))
            .unwrap_or_else(|| panic!("no cookie {name}"))
    }
}

fn code_of(reply: &Reply) -> String {
    reply.json()["code"].as_str().unwrap_or_default().to_owned()
}

#[test]
fn an_ordinary_sign_in_at_a_provider_reads_no_user_until_the_provider_is_asked_again() {
    let world = World::start(true);
    let mut ada = world.browser();
    ada.sign_in("sub-ada");
    let token = ada.dashboard_token("one");
    let other_tab = ada.dashboard_token("two");
    let refused = ada.users(&token);
    assert_eq!(refused.status, 403, "{}", refused.text());
    assert_eq!(code_of(&refused), "auth.fresh_signin_required");

    // The round trip: the provider is asked to sign in again, and the
    // browser comes back to the dashboard's exchange with the same
    // challenge and state.
    let back = ada.prove("sub-ada");
    assert_eq!(back.status, 303, "{}", back.text());
    let to = back.header("location").unwrap().to_owned();
    assert!(to.starts_with("/auth/dashboard?challenge="), "{to}");
    assert!(to.ends_with("&state=abc"), "{to}");
    assert_eq!(world.idp.asked("prompt").as_deref(), Some("login"));
    assert_eq!(world.idp.asked("max_age").as_deref(), Some("0"));
    // The session was kept, and with it the token and the other tab's.
    for token in [&token, &other_tab] {
        let answered = ada.users(token);
        assert_eq!(answered.status, 200, "{}", answered.text());
    }
    // The exchange goes on from where the browser was sent.
    assert_eq!(ada.get(&to).status, 302);
    assert!(
        world
            .events()
            .contains(&"dashboard.fresh_sign_in".to_owned())
    );
}

#[test]
fn a_proof_of_another_person_or_of_a_sign_in_that_is_not_new_proves_nothing() {
    let world = World::start(true);
    let mut ada = world.browser();
    ada.sign_in("sub-ada");
    let token = ada.dashboard_token("one");

    // Another person signs in at the provider for this proof.
    let reply = ada.prove("sub-bob");
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert!(reply.text().contains("someone else"), "{}", reply.text());
    assert_eq!(code_of(&ada.users(&token)), "auth.fresh_signin_required");

    // The provider answers with a sign-in that is ten minutes old.
    world.idp.signed_in_seconds_ago(Some(600));
    let reply = ada.prove("sub-ada");
    assert_eq!(reply.status, 403, "{}", reply.text());
    world.idp.signed_in_seconds_ago(None);
    assert_eq!(code_of(&ada.users(&token)), "auth.fresh_signin_required");

    // A new one is accepted.
    assert_eq!(ada.prove("sub-ada").status, 303);
    assert_eq!(ada.users(&token).status, 200);
}

#[test]
fn a_callback_that_comes_in_another_session_proves_neither() {
    let world = World::start(true);
    let mut ada = world.browser();
    ada.sign_in("sub-ada");
    let token = ada.dashboard_token("one");
    let mut other = world.browser();
    other.sign_in("sub-ada");
    let other_token = other.dashboard_token("two");

    let address = ada.begin_proof();
    let callback = ada.at_provider(&address, "sub-ada");
    // The flow's cookie is this browser's; the session cookie that comes
    // with the callback is the other session of the same person.
    let cookies = format!(
        "openseat_flow={}; openseat_session={}",
        ada.cookie("openseat_flow"),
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
    assert_eq!(code_of(&ada.users(&token)), "auth.fresh_signin_required");
    assert_eq!(
        code_of(&ada.users(&other_token)),
        "auth.fresh_signin_required"
    );
}

#[test]
fn a_provider_that_is_not_set_to_ask_again_cannot_prove_and_is_not_asked() {
    let world = World::start(false);
    let mut ada = world.browser();
    ada.sign_in("sub-ada");
    let token = ada.dashboard_token("one");
    assert_eq!(code_of(&ada.users(&token)), "auth.fresh_signin_required");
    for reply in [
        ada.get(&ada.fresh_path()),
        ada.post(
            "/auth/dashboard/fresh",
            &[("challenge", &challenge_of(&secret())), ("state", "abc")],
        ),
    ] {
        assert_eq!(reply.status, 403, "{}", reply.text());
        let text = reply.text();
        assert!(text.contains("openseat login --admin"), "{text}");
        assert!(
            !text.contains("<form") && !text.contains("href=\"http"),
            "{text}"
        );
        assert!(reply.header("set-cookie").is_none(), "no flow was begun");
    }
    assert_eq!(code_of(&ada.users(&token)), "auth.fresh_signin_required");
}
