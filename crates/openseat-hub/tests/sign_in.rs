//! Sign-in through a provider and from the CLI (stage 2a, gates G-1 and
//! G-2), against a test provider that runs inside this process.
//!
//! The Hub is the real one behind its real listener: the tests speak HTTP
//! to it as a browser and as the CLI do, and run the real `openseat`
//! binary. It is built inside the test process so that a test can move the
//! clock that sign-in goes by, and read the event log. One test starts the
//! real `openseat-hub` process instead, to restart it with a changed
//! configuration and to run `openseat-hub check`.

mod common;
#[path = "common/idp.rs"]
mod idp;

use common::{CliLogin, Hub, Jar, Reply, cli_command, http, run};
use idp::{CLIENT_SECRET, Idp, Person, Tamper};
use openseat_auth::Clock;
use openseat_hub::state::App;
use openseat_hub::{listener, startup};
use openseat_store::repo::{EventRepo, TokenRepo, UserRepo};
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::config::HubConfig;
use std::net::IpAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PASSWORD: &str = "a password of the test";

/// The clock of the host, moved forward by what a test adds.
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

/// The `[[auth.providers]]` entry of the OIDC test provider, with
/// accounts created for members of `data-team` and two mapped groups.
fn oidc_provider(id: &str, issuer: &str, secret: &Path) -> String {
    format!(
        "[[auth.providers]]\nid = \"{id}\"\nname = \"Example Corp\"\ntype = \"oidc\"\nfresh_sign_in = true\n\
         issuer = \"{issuer}\"\nclient_id = \"{}\"\nclient_secret_file = \"{}\"\n\
         create_accounts = [\"data-team\"]\n\
         [auth.providers.group_map]\n\"data-team\" = \"analysts\"\n\"traders-eu\" = \"traders\"\n",
        idp::CLIENT_ID,
        secret.display()
    )
}

/// The entry of the same provider's plain OAuth 2.0 addresses.
fn oauth2_provider(issuer: &str, secret: &Path, create_accounts: &str) -> String {
    format!(
        "[[auth.providers]]\nid = \"plain\"\nname = \"Plain OAuth\"\ntype = \"oauth2\"\n\
         authorize_url = \"{issuer}/authorize\"\ntoken_url = \"{issuer}/token\"\n\
         userinfo_url = \"{issuer}/userinfo\"\nclient_id = \"{}\"\n\
         client_secret_file = \"{}\"\nscopes = [\"read:user\"]\nsubject_claim = \"id\"\n\
         username_claim = \"login\"\ncreate_accounts = {create_accounts}\n",
        idp::CLIENT_ID,
        secret.display()
    )
}

fn hub_toml(dir: &Path, port: u16, auth: &str) -> String {
    format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:{port}\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
         [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\n[safeguards]\nallow_unprotected = true\n\
         {NAMES_NOT_RESOLVED}{auth}{1}",
        dir.display(),
        // On Postgres when `OPENSEAT_TEST_POSTGRES` names a server (5.1-C2):
        // the same role and schema on each call, so that a configuration
        // written again keeps the Hub's database.
        openseat_store::testing_postgres::database_table_for(dir)
    )
}

/// The hosts of the `github` template, listed so that making an integration
/// of it here does not depend on what this machine's resolver answers for
/// them: nothing in these tests calls them.
const NAMES_NOT_RESOLVED: &str =
    "[integrations]\nallow_private_hosts = [\"api.github.com\", \"github.com\"]\n";

/// Writes the client secret where only its owner can read it.
fn write_secret(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("client-secret");
    std::fs::write(&path, format!("{CLIENT_SECRET}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    path
}

/// A Hub inside this process, behind its real listener, and the test
/// provider it is configured with.
struct World {
    runtime: tokio::runtime::Runtime,
    dir: tempfile::TempDir,
    port: u16,
    idp: Idp,
    app: Arc<App>,
    clock: Arc<MovedClock>,
    _stop: tokio::sync::watch::Sender<bool>,
    /// A token of the administrator with every scope.
    admin: String,
}

impl World {
    /// A Hub with the OIDC provider `corp`, a second entry `other` for
    /// the same provider, and the OAuth 2.0 entry `plain`.
    fn start() -> World {
        Self::start_with("", |issuer, secret| {
            format!(
                "{}{}{}",
                oidc_provider("corp", issuer, secret),
                oidc_provider("other", issuer, secret)
                    .replace("\"analysts\"", "\"other-analysts\"")
                    .replace("\"traders\"", "\"other-traders\""),
                oauth2_provider(issuer, secret, "\"never\"")
            )
        })
    }

    fn start_with(auth: &str, providers: impl FnOnce(&str, &Path) -> String) -> World {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let idp = Idp::start(&runtime);
        let dir = tempfile::Builder::new()
            .prefix("osh")
            .tempdir_in("/tmp")
            .unwrap();
        let secret = write_secret(dir.path());
        // Held from here on: a port only found free can be taken by
        // another test before the server binds it.
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        held.set_nonblocking(true).unwrap();
        let port = held.local_addr().unwrap().port();
        let text = hub_toml(
            dir.path(),
            port,
            &format!("[auth]\n{auth}\n{}", providers(&idp.issuer(), &secret)),
        );
        let config = HubConfig::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        listener::install_crypto_provider();
        let clock = Arc::new(MovedClock::default());
        let (app, admin) = runtime.block_on(async {
            let app = startup::build_with_clock(config, None, clock.clone())
                .await
                .unwrap();
            let otp = app.auth.init_admin("admin", None).await.unwrap().password;
            let admin = token_for(&app, "admin", &otp, true).await;
            (app, admin)
        });
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let server = startup::server(&app);
        runtime.spawn(async move {
            let tcp = tokio::net::TcpListener::from_std(held).unwrap();
            listener::serve(server, tcp, None, stopping, Duration::from_secs(1)).await;
        });
        let world = World {
            runtime,
            dir,
            port,
            idp,
            app,
            clock,
            _stop: stop,
            admin,
        };
        world.wait_until_it_answers();
        world
    }

    fn wait_until_it_answers(&self) {
        for _ in 0..200 {
            if std::net::TcpStream::connect(("127.0.0.1", self.port)).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("the Hub does not listen");
    }

    fn origin(&self) -> String {
        format!("http://localhost:{}", self.port)
    }

    fn host(&self) -> String {
        format!("localhost:{}", self.port)
    }

    /// A request of the API, with a token or without.
    fn api(&self, method: &str, path: &str, token: Option<&str>, json: Option<&str>) -> Reply {
        let bearer = token.map(|t| format!("Bearer {t}"));
        let mut headers: Vec<(&str, &str)> = Vec::new();
        if let Some(bearer) = &bearer {
            headers.push(("Authorization", bearer));
        }
        if json.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        http(
            self.port,
            method,
            &self.host(),
            path,
            &headers,
            json.map(str::as_bytes),
        )
    }

    /// The account as the administrator sees it.
    fn user(&self, name: &str) -> Reply {
        self.api(
            "GET",
            &format!("/api/v1/users/{name}"),
            Some(&self.admin),
            None,
        )
    }

    fn groups_of(&self, name: &str) -> Vec<String> {
        let user = self.user(name);
        assert_eq!(user.status, 200, "{}", user.text());
        user.json()["groups"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| g.as_str().unwrap().to_owned())
            .collect()
    }

    /// Runs the real CLI as the administrator, signed in with a password.
    fn admin_cli(&self, args: &[&str]) -> common::Ran {
        let config_dir = self.dir.path().join("cli").join("admin");
        if !config_dir.join("config.toml").exists() {
            let server = self.origin();
            let login = cli_command(
                &config_dir,
                &[
                    "login",
                    "--server",
                    &server,
                    "--username",
                    "admin",
                    "--password-stdin",
                    "--admin",
                ],
            );
            run(login, Some(&format!("{PASSWORD}\n"))).ok();
        }
        run(cli_command(&config_dir, args), None)
    }

    /// The kinds of all recorded events.
    fn event_kinds(&self) -> Vec<String> {
        self.runtime.block_on(async {
            self.app.events.flush().await;
            let events = self.app.store.list_events(None, None, 1000).await.unwrap();
            events.into_iter().map(|e| e.kind).collect()
        })
    }

    fn browser(&self) -> Browser<'_> {
        Browser {
            world: self,
            jar: Jar::default(),
        }
    }

    /// Starts a CLI sign-in over the API, as `openseat login` does.
    fn device_start(&self, scopes: Option<&str>) -> (String, String) {
        let body = match scopes {
            Some(scopes) => format!("{{\"label\":\"build server\",\"scopes\":{scopes}}}"),
            None => "{\"label\":\"build server\"}".to_owned(),
        };
        let reply = self.api("POST", "/api/v1/auth/device", None, Some(&body));
        assert_eq!(reply.status, 200, "{}", reply.text());
        let json = reply.json();
        assert_eq!(json["expires_in"], 600);
        assert_eq!(json["interval"], 5);
        assert_eq!(
            json["verification_uri"],
            format!("{}/auth/device", self.origin())
        );
        (
            json["device_code"].as_str().unwrap().to_owned(),
            json["user_code"].as_str().unwrap().to_owned(),
        )
    }

    fn device_poll(&self, device_code: &str) -> Reply {
        self.api(
            "POST",
            "/api/v1/auth/device/token",
            None,
            Some(&format!("{{\"device_code\":\"{device_code}\"}}")),
        )
    }
}

/// A password exchanged for a token, replacing the one-time password.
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

fn form_encode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(name, value)| format!("{name}={}", openseat_types::api::encode_segment(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// What a browser does: it keeps the Hub host's cookies and follows the
/// redirects the test tells it to.
struct Browser<'a> {
    world: &'a World,
    jar: Jar,
}

impl Browser<'_> {
    fn request(
        &mut self,
        method: &str,
        path: &str,
        origin: Option<&str>,
        body: Option<&str>,
    ) -> Reply {
        let cookies = self.jar.header();
        let mut headers: Vec<(&str, &str)> = Vec::new();
        if !cookies.is_empty() {
            headers.push(("Cookie", &cookies));
        }
        if let Some(origin) = origin {
            headers.push(("Origin", origin));
        }
        if body.is_some() {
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
        self.request("GET", path, None, None)
    }

    /// A form of the Hub's own pages, posted by the Hub's own page.
    fn post(&mut self, path: &str, form: &[(&str, &str)]) -> Reply {
        let origin = self.world.origin();
        self.request("POST", path, Some(&origin), Some(&form_encode(form)))
    }

    /// Follows an address at the provider, where `sub` signs in, and
    /// returns the path on the Hub that the provider sends the browser
    /// back to.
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

    /// Chooses a provider on the sign-in page and signs in there as `sub`.
    /// Returns the path of the callback, not yet requested.
    fn go_to_provider_and_back(&mut self, provider: &str, sub: &str, return_to: &str) -> String {
        let begun = self.get(&format!(
            "/auth/signin/{provider}?return={}",
            openseat_types::api::encode_segment(return_to)
        ));
        assert_eq!(begun.status, 302, "{}", begun.text());
        assert!(self.jar.has("openseat_flow"), "{:?}", begun.headers);
        let address = begun.header("location").unwrap().to_owned();
        self.at_provider(&address, sub)
    }

    /// The whole sign-in through a provider. Returns the Hub's answer to
    /// the callback.
    fn sign_in(&mut self, provider: &str, sub: &str) -> Reply {
        let callback = self.go_to_provider_and_back(provider, sub, "/");
        let reply = self.get(&callback);
        assert!(
            !self.jar.has("openseat_flow"),
            "the flow cookie is cleared after the callback"
        );
        reply
    }

    /// The name the front page shows, if someone is signed in.
    fn signed_in_as(&mut self) -> Option<String> {
        let page = self.get("/");
        if page.status != 200 {
            return None;
        }
        let text = page.text();
        let (_, rest) = text.split_once("signed in as <strong>")?;
        rest.split_once("</strong>")
            .map(|(name, _)| name.to_owned())
    }

    fn sign_in_with_password(&mut self, user: &str, password: &str) -> Reply {
        self.post(
            "/auth/signin",
            &[("username", user), ("password", password), ("return", "/")],
        )
    }
}

/// Asserts that a page refuses with the status and shows the code.
#[track_caller]
fn refused(reply: &Reply, status: u16, code: &str) {
    assert_eq!(reply.status, status, "{}", reply.text());
    assert!(
        reply.text().contains(&format!("<code>{code}</code>")),
        "the page does not show {code}: {}",
        reply.text()
    );
    assert!(
        !reply
            .set_cookies()
            .iter()
            .any(|c| c.starts_with("openseat_session=") && c.len() > "openseat_session=".len()),
        "a refused sign-in sets no session"
    );
}

fn ada() -> Person {
    Person::new(
        "sub-ada",
        1001,
        "ada",
        &["data-team", "traders-eu", "unmapped"],
    )
}

// ----- G-1: provider sign-in -----

#[test]
fn a_user_in_an_allowed_group_gets_an_account_with_the_default_role_and_the_mapped_groups() {
    let world = World::start();
    world.idp.person(ada());
    // The server tells a client that it has a provider.
    let meta = world.api("GET", "/api/v1/meta", None, None).json();
    assert_eq!(meta["providers"][0]["id"], "corp");
    assert_eq!(meta["providers"][0]["name"], "Example Corp");
    let page = world.browser().get("/auth/signin");
    assert!(
        page.text()
            .contains("href=\"/auth/signin/corp?return=%2F\""),
        "{}",
        page.text()
    );

    assert_eq!(world.user("ada").status, 404);
    let mut browser = world.browser();
    let reply = browser.sign_in("corp", "sub-ada");
    assert_eq!(reply.status, 303, "{}", reply.text());
    assert_eq!(reply.header("location"), Some("/"));
    assert_eq!(browser.signed_in_as().as_deref(), Some("ada"));

    let user = world.user("ada").json();
    assert_eq!(user["role"], "viewer");
    assert_eq!(user["email"], "ada@example.com");
    assert_eq!(user["must_change_password"], false);
    assert_eq!(world.groups_of("ada"), ["analysts", "traders"]);
    // The account has no local password.
    let mut other = world.browser();
    assert_eq!(other.sign_in_with_password("ada", PASSWORD).status, 401);
    // The request asked for the code flow with PKCE and a nonce.
    assert_eq!(
        world.idp.asked("code_challenge_method").as_deref(),
        Some("S256")
    );
    assert!(world.idp.asked("nonce").is_some());
    assert_eq!(
        world.idp.asked("redirect_uri"),
        Some(format!("{}/auth/callback/corp", world.origin()))
    );
    assert_eq!(
        world.idp.asked("scope").as_deref(),
        Some("openid profile email")
    );
}

/// Stage 5 (C39): a group of 2000 bytes is not stored, only matched, so
/// it does not refuse the sign-in: it matches nothing, and the other
/// groups are mapped. A claimed name of 2000 bytes gives the account's
/// name as before: cut to 64 characters.
#[test]
fn a_group_of_2000_bytes_matches_nothing_and_a_long_name_is_cut_as_before() {
    let world = World::start();
    let long_group = "g".repeat(2000);
    let long_name = "a".repeat(2000);
    world.idp.person(Person::new(
        "sub-long",
        1002,
        &long_name,
        &["data-team", &long_group, "traders-eu"],
    ));
    let mut browser = world.browser();
    let reply = browser.sign_in("corp", "sub-long");
    assert_eq!(reply.status, 303, "{}", reply.text());
    let name = "a".repeat(64);
    assert_eq!(browser.signed_in_as().as_deref(), Some(name.as_str()));
    assert_eq!(world.groups_of(&name), ["analysts", "traders"]);
}

#[test]
fn an_address_is_verified_only_when_the_provider_says_so() {
    let world = World::start();
    world.idp.person(ada());
    let mut checked = Person::new("sub-cleo", 1002, "cleo", &["data-team"]);
    checked.email_verified = Some(true);
    world.idp.person(checked);
    let mut denied = Person::new("sub-dan", 1003, "dan", &["data-team"]);
    denied.email_verified = Some(false);
    world.idp.person(denied);
    for sub in ["sub-ada", "sub-cleo", "sub-dan"] {
        assert_eq!(world.browser().sign_in("corp", sub).status, 303);
    }
    let verified = |name: &str| {
        world.runtime.block_on(async {
            let user = world.app.store.user_by_name(name).await.unwrap().unwrap();
            (user.email.is_some(), user.email_verified)
        })
    };
    // No claim, or a false one: the address is kept but not verified.
    assert_eq!(verified("ada"), (true, false));
    assert_eq!(verified("cleo"), (true, true));
    assert_eq!(verified("dan"), (true, false));
    // An administrator who sets the address vouches for it.
    let revision = world.user("ada").json()["revision"].to_string();
    let bearer = format!("Bearer {}", world.admin);
    let reply = http(
        world.port,
        "PATCH",
        &world.host(),
        "/api/v1/users/ada",
        &[
            ("Authorization", bearer.as_str()),
            ("Content-Type", "application/json"),
            ("If-Match", revision.as_str()),
        ],
        Some(br#"{"email": "ada@example.com"}"#),
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(verified("ada"), (true, true));
}

#[test]
fn the_account_page_switches_mail_off_and_on_for_the_one_signed_in() {
    use openseat_auth::recipients::StoreRecipients;
    use openseat_types::ports::Recipients;
    let world = World::start();
    world.idp.person(ada());
    let mut browser = world.browser();
    assert_eq!(browser.sign_in("corp", "sub-ada").status, 303);
    let mail_off = || {
        world.runtime.block_on(async {
            let ada = world.app.store.user_by_name("ada").await.unwrap().unwrap();
            let address = openseat_types::mail::Address::parse("ADA@example.com").unwrap();
            let recipients = StoreRecipients::new(Arc::new(world.app.store.clone()));
            let wanted = recipients.wants_mail(&address).await.unwrap();
            // The switch, and what the recipients make of it.
            assert_eq!(ada.mail_off, !wanted);
            ada.mail_off
        })
    };
    let page = browser.get("/auth/account");
    assert_eq!(page.status, 200, "{}", page.text());
    assert!(
        page.text().contains("action=\"/auth/account/mail/off\""),
        "{}",
        page.text()
    );
    assert!(!mail_off());

    // From another origin: refused, nothing changes.
    for origin in ["https://evil.example", "null"] {
        let reply = browser.request("POST", "/auth/account/mail/off", Some(origin), Some(""));
        assert_eq!(reply.status, 403, "{origin}: {}", reply.text());
        assert_eq!(reply.json()["code"], "auth.origin_refused");
    }
    assert!(!mail_off());

    // Not signed in: to the sign-in page, nothing changes.
    let mut stranger = world.browser();
    let origin = world.origin();
    let reply = stranger.request("POST", "/auth/account/mail/off", Some(&origin), Some(""));
    assert_eq!(reply.status, 303, "{}", reply.text());
    assert!(
        reply
            .header("location")
            .unwrap()
            .starts_with("/auth/signin"),
        "{:?}",
        reply.header("location")
    );
    assert!(!mail_off());

    // Off, then on, from the page itself.
    let reply = browser.post("/auth/account/mail/off", &[]);
    assert_eq!(reply.status, 303, "{}", reply.text());
    assert_eq!(reply.header("location"), Some("/auth/account"));
    assert!(mail_off());
    let page = browser.get("/auth/account");
    assert!(
        page.text().contains("The Hub sends you no mail."),
        "{}",
        page.text()
    );
    let reply = browser.post("/auth/account/mail/on", &[]);
    assert_eq!(reply.status, 303, "{}", reply.text());
    assert!(!mail_off());
    // Any other word is no page.
    let reply = browser.post("/auth/account/mail/maybe", &[]);
    assert_eq!(reply.status, 404, "{}", reply.text());
    assert!(!mail_off());
}

#[test]
fn a_user_outside_the_allowed_groups_gets_no_account() {
    let world = World::start();
    world
        .idp
        .person(Person::new("sub-eve", 1002, "eve", &["traders-eu"]));
    let mut browser = world.browser();
    let reply = browser.sign_in("corp", "sub-eve");
    refused(&reply, 403, "auth.no_account");
    assert_eq!(browser.signed_in_as(), None);
    assert_eq!(world.user("eve").status, 404);
    assert!(
        world
            .event_kinds()
            .contains(&"sign_in.provider_refused".to_owned())
    );
}

#[test]
fn a_taken_user_name_is_refused_and_after_linking_the_user_signs_in_as_the_linked_account() {
    let world = World::start();
    world
        .admin_cli(&["admin", "users", "create", "bob", "--role", "publisher"])
        .ok();
    // The provider writes the name with a capital; the rule makes it `bob`.
    world
        .idp
        .person(Person::new("sub-bob", 1003, "Bob", &["data-team"]));
    let mut browser = world.browser();
    refused(
        &browser.sign_in("corp", "sub-bob"),
        403,
        "auth.username_taken",
    );
    assert_eq!(browser.signed_in_as(), None);

    world
        .admin_cli(&[
            "admin",
            "users",
            "link",
            "bob",
            "--provider",
            "corp",
            "--subject",
            "sub-bob",
        ])
        .ok();
    let listed = world
        .admin_cli(&["admin", "users", "identities", "bob"])
        .ok();
    assert!(listed.stdout.contains("corp  sub-bob"), "{}", listed.stdout);
    let reply = browser.sign_in("corp", "sub-bob");
    assert_eq!(reply.status, 303, "{}", reply.text());
    assert_eq!(browser.signed_in_as().as_deref(), Some("bob"));
    // The linked account is the existing one, with its role, and gets the
    // provider's groups.
    assert_eq!(world.user("bob").json()["role"], "publisher");
    assert_eq!(world.groups_of("bob"), ["analysts"]);

    // `--remove-password` ends the use of the local password.
    let bob = world
        .runtime
        .block_on(world.app.store.user_by_name("bob"))
        .unwrap()
        .unwrap();
    assert!(bob.password_hash.is_some());
    world
        .admin_cli(&[
            "admin",
            "users",
            "link",
            "bob",
            "--provider",
            "corp",
            "--subject",
            "sub-bob",
            "--remove-password",
        ])
        .ok();
    let bob = world
        .runtime
        .block_on(world.app.store.user_by_name("bob"))
        .unwrap()
        .unwrap();
    assert!(bob.password_hash.is_none());

    // Unlinked, the identity signs nobody in.
    world
        .admin_cli(&[
            "admin",
            "users",
            "unlink",
            "bob",
            "--provider",
            "corp",
            "--subject",
            "sub-bob",
        ])
        .ok();
    let mut again = world.browser();
    refused(
        &again.sign_in("corp", "sub-bob"),
        403,
        "auth.username_taken",
    );
}

#[test]
fn a_disabled_account_is_refused() {
    let world = World::start();
    world.idp.person(ada());
    let mut browser = world.browser();
    assert_eq!(browser.sign_in("corp", "sub-ada").status, 303);
    world
        .admin_cli(&["admin", "users", "update", "ada", "--disable"])
        .ok();
    let mut again = world.browser();
    refused(
        &again.sign_in("corp", "sub-ada"),
        403,
        "auth.account_disabled",
    );
    assert_eq!(again.signed_in_as(), None);
    // The session from before the account was disabled is over too.
    assert_eq!(browser.signed_in_as(), None);
}

#[test]
fn groups_follow_the_provider_at_the_next_sign_in_and_a_missing_claim_changes_nothing() {
    let world = World::start();
    world.idp.person(ada());
    // A local group the administrator put the user in is never touched.
    assert_eq!(world.browser().sign_in("corp", "sub-ada").status, 303);
    world
        .admin_cli(&["admin", "groups", "create", "locals", "--member", "ada"])
        .ok();
    assert_eq!(world.groups_of("ada"), ["analysts", "locals", "traders"]);

    // Removed from a group at the provider: removed here at the next sign-in.
    world
        .idp
        .person(Person::new("sub-ada", 1001, "ada", &["data-team"]));
    assert_eq!(world.groups_of("ada"), ["analysts", "locals", "traders"]);
    assert_eq!(world.browser().sign_in("corp", "sub-ada").status, 303);
    assert_eq!(world.groups_of("ada"), ["analysts", "locals"]);

    // No groups claim at all: nothing changes, and an event says so.
    assert!(
        !world
            .event_kinds()
            .contains(&"sign_in.groups_unchanged".to_owned())
    );
    let mut silent = ada();
    silent.groups = None;
    world.idp.person(silent);
    assert_eq!(world.browser().sign_in("corp", "sub-ada").status, 303);
    assert_eq!(world.groups_of("ada"), ["analysts", "locals"]);
    assert!(
        world
            .event_kinds()
            .contains(&"sign_in.groups_unchanged".to_owned())
    );

    // An empty list removes the user from all of the provider's groups.
    world.idp.person(Person::new("sub-ada", 1001, "ada", &[]));
    assert_eq!(world.browser().sign_in("corp", "sub-ada").status, 303);
    assert_eq!(world.groups_of("ada"), ["locals"]);

    // The members of a provider's group are not the administrator's to set.
    let refused = world.admin_cli(&["admin", "groups", "add", "analysts", "admin"]);
    assert_ne!(refused.code, 0, "{}", refused.all());
    assert!(
        refused.all().contains("belongs to the sign-in provider"),
        "{}",
        refused.all()
    );
}

/// The token a person signed in to `browser` approves for a command line.
/// One with `admin` is approved by a new sign-in at the provider as `sub`.
fn approved_token(world: &World, browser: &mut Browser, scopes: Option<&str>, sub: &str) -> String {
    let (device_code, user_code) = world.device_start(scopes);
    let mut reply = browser.post(
        "/auth/device",
        &[("user_code", &user_code), ("action", "approve")],
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    if let Some((_, rest)) = reply.text().split_once("<a class=\"choice\" href=\"") {
        let address = rest.split_once('"').unwrap().0.replace("&amp;", "&");
        let callback = browser.at_provider(&address, sub);
        reply = browser.get(&callback);
    }
    assert!(
        reply.text().contains("The sign-in is approved"),
        "{}",
        reply.text()
    );
    world.clock.0.fetch_add(6_000, Ordering::Relaxed);
    let poll = world.device_poll(&device_code);
    assert_eq!(poll.status, 200, "{}", poll.text());
    poll.json()["token"].as_str().unwrap().to_owned()
}

/// Journey CUJ-R2 of the roles design: the operator maps the provider's
/// group to one of the Hub, an administrator gives that group a role, and
/// who is in the provider's group has the role from their first sign-in to
/// the first one after they left it.
#[test]
fn members_of_a_providers_group_publish_until_the_sign_in_after_they_leave_it() {
    let world = World::start_with("", |issuer, secret| {
        oidc_provider("corp", issuer, secret)
            .replace("[\"data-team\"]", "\"always\"")
            .replace(
                "\"data-team\" = \"analysts\"",
                "\"data-publishers\" = \"publishers\"",
            )
    });
    // The first sign-in makes the groups of the map, and an administrator
    // gives one a role.
    world.idp.person(Person::new("sub-bob", 1003, "bob", &[]));
    assert_eq!(world.browser().sign_in("corp", "sub-bob").status, 303);
    world
        .admin_cli(&["admin", "groups", "role", "publishers", "publisher"])
        .ok();

    let ada = |groups: &[&str]| Person::new("sub-ada", 1001, "ada", groups);
    world.idp.person(ada(&["data-publishers"]));
    let mut browser = world.browser();
    assert_eq!(browser.sign_in("corp", "sub-ada").status, 303);
    let user = world.user("ada").json();
    assert_eq!(user["role"], "viewer");
    assert_eq!(
        user["roles"],
        serde_json::json!([
            {"name": "viewer", "via": "direct"},
            {"name": "publisher", "via": "group:publishers"}
        ])
    );
    let token = approved_token(&world, &mut browser, None, "sub-ada");
    let create = |name: &str| {
        let body = format!("{{\"name\":\"{name}\",\"type\":\"fastapi\"}}");
        world.api("POST", "/api/v1/spaces", Some(&token), Some(&body))
    };
    let made = create("first");
    assert_eq!(made.status, 201, "{}", made.text());

    // Removed at the provider: nothing changes until the next sign-in, and
    // then the same token makes no more spaces.
    world.idp.person(ada(&[]));
    let made = create("second");
    assert_eq!(made.status, 201, "{}", made.text());
    assert_eq!(world.browser().sign_in("corp", "sub-ada").status, 303);
    let refused = create("third");
    assert_eq!(refused.status, 403, "{}", refused.text());
    assert_eq!(refused.json()["code"], "auth.forbidden");
    let user = world.user("ada").json();
    assert_eq!(user["groups"], serde_json::json!([]));
    assert_eq!(
        user["roles"],
        serde_json::json!([{"name": "viewer", "via": "direct"}])
    );
}

/// A provider may take `admin` away from the only account that holds it
/// through a group: its sign-in goes on, and the administrator who holds
/// the role directly is left.
#[test]
fn a_provider_that_drops_the_only_administrator_by_a_group_leaves_the_direct_one() {
    let world = World::start_with("groups_may_hold_admin = true\n", |issuer, secret| {
        oidc_provider("corp", issuer, secret)
    });
    world.idp.person(ada());
    let mut browser = world.browser();
    assert_eq!(browser.sign_in("corp", "sub-ada").status, 303);
    world
        .admin_cli(&["admin", "groups", "role", "traders", "admin"])
        .ok();
    let token = approved_token(&world, &mut browser, Some(WITH_ADMIN), "sub-ada");
    let events = |token: &str| world.api("GET", "/api/v1/events", Some(token), None);
    let read = events(&token);
    assert_eq!(read.status, 200, "{}", read.text());

    world
        .idp
        .person(Person::new("sub-ada", 1001, "ada", &["data-team"]));
    let mut again = world.browser();
    assert_eq!(again.sign_in("corp", "sub-ada").status, 303);
    assert_eq!(again.signed_in_as().as_deref(), Some("ada"));
    assert_eq!(world.groups_of("ada"), ["analysts"]);
    assert_eq!(
        world.user("ada").json()["roles"],
        serde_json::json!([{"name": "viewer", "via": "direct"}])
    );
    let refused = events(&token);
    assert_eq!(refused.status, 403, "{}", refused.text());
    assert_eq!(refused.json()["code"], "auth.forbidden");

    // The direct administrator is as before.
    let admin = world.user("admin").json();
    assert_eq!(
        admin["roles"],
        serde_json::json!([{"name": "admin", "via": "direct"}])
    );
    let read = events(&world.admin);
    assert_eq!(read.status, 200, "{}", read.text());
}

#[test]
fn a_callback_with_a_wrong_or_reused_state_is_refused() {
    let world = World::start();
    world.idp.person(ada());

    // A wrong state.
    let mut browser = world.browser();
    let callback = browser.go_to_provider_and_back("corp", "sub-ada", "/");
    let (path, _) = callback.split_once("&state=").unwrap();
    let reply = browser.get(&format!("{path}&state=not-the-state"));
    refused(&reply, 400, "auth.provider_error");
    assert!(!browser.jar.has("openseat_flow"));
    // The flow is over: the right state does not work afterwards either.
    refused(&browser.get(&callback), 400, "auth.provider_error");
    assert_eq!(browser.signed_in_as(), None);

    // No state at all, and no cookie at all.
    let mut browser = world.browser();
    let callback = browser.go_to_provider_and_back("corp", "sub-ada", "/");
    refused(&browser.get(path), 400, "auth.provider_error");
    refused(&world.browser().get(&callback), 400, "auth.provider_error");

    // A state that was used: the browser has no flow any more, and whoever
    // kept the cookie finds that the code works once.
    let mut browser = world.browser();
    let callback = browser.go_to_provider_and_back("corp", "sub-ada", "/");
    let kept = browser.jar.clone();
    assert_eq!(browser.get(&callback).status, 303);
    refused(&browser.get(&callback), 400, "auth.provider_error");
    let mut thief = Browser {
        world: &world,
        jar: kept,
    };
    refused(&thief.get(&callback), 400, "auth.provider_error");
    assert_eq!(thief.signed_in_as(), None);
}

#[test]
fn a_callback_on_another_providers_address_is_refused() {
    let world = World::start();
    world.idp.person(ada());
    let mut browser = world.browser();
    let callback = browser.go_to_provider_and_back("corp", "sub-ada", "/");
    let elsewhere = callback.replace("/auth/callback/corp", "/auth/callback/other");
    assert_ne!(elsewhere, callback);
    refused(&browser.get(&elsewhere), 400, "auth.provider_error");
    assert_eq!(browser.signed_in_as(), None);
    // An address of no provider is no page.
    let nowhere = callback.replace("/auth/callback/corp", "/auth/callback/nobody");
    assert_eq!(world.browser().get(&nowhere).status, 404);
}

#[test]
fn an_id_token_with_a_wrong_nonce_audience_issuer_or_expiry_is_refused() {
    let world = World::start();
    world.idp.person(ada());
    for how in [
        Tamper::WrongNonce,
        Tamper::WrongAudience,
        Tamper::WrongIssuer,
        Tamper::Expired,
    ] {
        world.idp.tamper(how);
        let mut browser = world.browser();
        let reply = browser.sign_in("corp", "sub-ada");
        assert_eq!(reply.status, 400, "{how:?}: {}", reply.text());
        refused(&reply, 400, "auth.provider_error");
        assert_eq!(browser.signed_in_as(), None, "{how:?}");
    }
    // No account was made on the way.
    assert_eq!(world.user("ada").status, 404);
    world.idp.tamper(Tamper::None);
    assert_eq!(world.browser().sign_in("corp", "sub-ada").status, 303);
}

#[test]
fn a_client_secret_the_provider_refuses_is_named_on_the_page_and_in_the_event() {
    let world = World::start_with("", |issuer, secret| {
        let wrong = secret.with_file_name("wrong-secret");
        std::fs::write(&wrong, "not the provider's secret\n").unwrap();
        std::fs::set_permissions(&wrong, std::fs::Permissions::from_mode(0o600)).unwrap();
        oidc_provider("corp", issuer, &wrong)
    });
    world.idp.person(ada());
    let mut browser = world.browser();
    let reply = browser.sign_in("corp", "sub-ada");
    refused(&reply, 503, "auth.provider_misconfigured");
    assert!(
        reply
            .text()
            .contains("does not accept the Hub&#39;s client id and secret"),
        "{}",
        reply.text()
    );
    // `openseat-hub check` cannot see this; the event says it.
    let reasons = world.runtime.block_on(async {
        world.app.events.flush().await;
        let events = world.app.store.list_events(None, None, 1000).await.unwrap();
        events
            .into_iter()
            .filter(|e| e.kind == "sign_in.provider_refused")
            .map(|e| e.detail["reason"].as_str().unwrap_or("").to_owned())
            .collect::<Vec<_>>()
    });
    assert_eq!(reasons.len(), 1, "{reasons:?}");
    assert!(
        reasons[0].contains("does not accept the Hub's client id and secret"),
        "{reasons:?}"
    );
}

#[test]
fn a_return_address_on_another_site_is_not_followed() {
    let world = World::start();
    world.idp.person(ada());
    for hostile in [
        "https://evil.example/",
        "//evil.example/",
        "/\\evil.example",
    ] {
        let mut browser = world.browser();
        let callback = browser.go_to_provider_and_back("corp", "sub-ada", hostile);
        let reply = browser.get(&callback);
        assert_eq!(reply.status, 303);
        assert_eq!(reply.header("location"), Some("/"), "{hostile}");
    }
    // A path on the Hub host is followed.
    let mut browser = world.browser();
    let callback = browser.go_to_provider_and_back("corp", "sub-ada", "/auth/device");
    assert_eq!(
        browser.get(&callback).header("location"),
        Some("/auth/device")
    );
}

/// With the dashboard on, a sign-in through a provider ends where one with a
/// password does (FE-37).
#[test]
fn a_publisher_who_signs_in_through_a_provider_lands_on_the_dashboard() {
    for (role, on, dashboard) in [
        ("publisher", true, true),
        ("viewer", true, false),
        ("publisher", false, false),
    ] {
        let world = World::start_with("", |issuer, secret| {
            format!(
                "{}{}",
                oidc_provider("corp", issuer, secret).replace(
                    "create_accounts",
                    &format!("default_role = \"{role}\"\ncreate_accounts")
                ),
                if on {
                    "[dashboard]\nenabled = true\nhost = \"dash.test\"\n"
                } else {
                    ""
                }
            )
        });
        world.idp.person(ada());
        let landing = if dashboard {
            format!("http://dash.test:{}/", world.port)
        } else {
            "/".to_owned()
        };
        let reply = world.browser().sign_in("corp", "sub-ada");
        assert_eq!(reply.status, 303, "{}", reply.text());
        assert_eq!(reply.header("location"), Some(&*landing), "{role} {on}");
        // An address that was asked for is kept; a hostile one is not.
        for (asked, ends) in [
            ("/auth/account", "/auth/account"),
            ("//evil.example/", &*landing),
        ] {
            let mut browser = world.browser();
            let callback = browser.go_to_provider_and_back("corp", "sub-ada", asked);
            let reply = browser.get(&callback);
            assert_eq!(reply.header("location"), Some(ends), "{role} {on} {asked}");
        }
    }
}

#[test]
fn a_provider_account_with_the_email_address_of_a_local_account_does_not_sign_in_as_it() {
    let world = World::start();
    world
        .admin_cli(&[
            "admin",
            "users",
            "create",
            "dave",
            "--role",
            "admin",
            "--email",
            "dave@example.com",
        ])
        .ok();
    // Someone at the provider with the same email address and another name.
    let mut impostor = Person::new("sub-mallory", 1004, "mallory", &["data-team"]);
    impostor.email = "dave@example.com".to_owned();
    world.idp.person(impostor.clone());
    let mut browser = world.browser();
    assert_eq!(browser.sign_in("corp", "sub-mallory").status, 303);
    assert_eq!(browser.signed_in_as().as_deref(), Some("mallory"));
    assert_eq!(world.user("mallory").json()["role"], "viewer");
    let linked = world
        .admin_cli(&["admin", "users", "identities", "dave"])
        .ok();
    assert!(linked.stdout.contains("No identity"), "{}", linked.stdout);

    // Outside the allowed groups, the same address gets no account at all.
    impostor.sub = "sub-trudy".to_owned();
    impostor.username = "trudy".to_owned();
    impostor.groups = Some(vec![]);
    world.idp.person(impostor);
    let mut browser = world.browser();
    refused(
        &browser.sign_in("corp", "sub-trudy"),
        403,
        "auth.no_account",
    );
}

#[test]
fn changing_the_issuer_under_the_same_id_makes_the_provider_unusable() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let first = Idp::start(&runtime);
    let second = Idp::start(&runtime);
    first.person(ada());
    second.person(ada());
    let issuer = first.issuer();
    let mut hub = Hub::with_config(|dir, port| {
        let secret = write_secret(dir);
        hub_toml(dir, port, &oidc_provider("corp", &issuer, &secret))
    });
    hub.operator(&["init-admin"]).ok();
    let checked = hub.operator(&["check"]);
    assert!(
        checked.stdout.contains("provider corp (oidc"),
        "{}",
        checked.all()
    );
    assert!(
        checked
            .stdout
            .contains("usable: its configuration was read"),
        "{}",
        checked.all()
    );
    assert!(
        checked
            .stdout
            .contains(&format!("{}/auth/callback/corp", hub.hub_origin())),
        "{}",
        checked.all()
    );
    hub.start();

    // A sign-in through the provider records its issuer.
    let sign_in = |hub: &Hub, idp: &Idp| -> Reply {
        let begun = http(
            hub.port,
            "GET",
            &hub.hub_host(),
            "/auth/signin/corp",
            &[],
            None,
        );
        if begun.status != 302 {
            return begun;
        }
        let mut jar = Jar::default();
        jar.take(&begun);
        let address = begun.header("location").unwrap();
        idp.next_user("sub-ada");
        let at = http(
            idp.port,
            "GET",
            &format!("127.0.0.1:{}", idp.port),
            address.strip_prefix(&idp.issuer()).unwrap(),
            &[],
            None,
        );
        let back = at.header("location").unwrap();
        http(
            hub.port,
            "GET",
            &hub.hub_host(),
            back.strip_prefix(&hub.hub_origin()).unwrap(),
            &[("Cookie", &jar.header())],
            None,
        )
    };
    assert_eq!(sign_in(&hub, &first).status, 303);
    hub.stop();

    // The same id, another issuer.
    let secret = hub.dir.path().join("client-secret");
    std::fs::write(
        hub.config_path(),
        hub_toml(
            hub.dir.path(),
            hub.port,
            &oidc_provider("corp", &second.issuer(), &secret),
        ),
    )
    .unwrap();
    let checked = hub.operator(&["check"]);
    assert_ne!(checked.code, 0, "{}", checked.all());
    assert!(
        checked.stdout.contains("auth.provider_misconfigured"),
        "{}",
        checked.all()
    );
    assert!(
        checked.stdout.contains(&first.issuer()),
        "{}",
        checked.all()
    );
    assert!(checked.stdout.contains("never reused"), "{}", checked.all());

    // The Hub starts, without the provider.
    hub.start();
    let reply = sign_in(&hub, &second);
    refused(&reply, 503, "auth.provider_misconfigured");
    let meta = hub.api("GET", "/api/v1/meta", None, None).json();
    assert!(meta.get("providers").is_none(), "{meta}");
    assert!(hub.log().contains("is not used"), "{}", hub.log());

    // With the address restored, the provider works again.
    hub.stop();
    std::fs::write(
        hub.config_path(),
        hub_toml(
            hub.dir.path(),
            hub.port,
            &oidc_provider("corp", &issuer, &secret),
        ),
    )
    .unwrap();
    hub.start();
    assert_eq!(sign_in(&hub, &first).status, 303);
}

#[test]
fn with_local_sign_in_for_administrators_only_another_users_password_is_refused() {
    let world = World::start_with("local = \"admin_only\"", |issuer, secret| {
        oidc_provider("corp", issuer, secret)
    });
    // A publisher with a password of their own.
    let created = world
        .admin_cli(&[
            "--json",
            "admin",
            "users",
            "create",
            "erin",
            "--role",
            "publisher",
        ])
        .ok();
    let otp =
        serde_json::from_str::<serde_json::Value>(&created.stdout).unwrap()["one_time_password"]
            .as_str()
            .unwrap()
            .to_owned();
    // Neither the one-time password nor any other gets erin in: not on
    // the page, not from the CLI.
    for password in [otp.as_str(), PASSWORD] {
        let mut browser = world.browser();
        let reply = browser.sign_in_with_password("erin", password);
        assert_eq!(reply.status, 401, "{}", reply.text());
        assert_eq!(browser.signed_in_as(), None);
        let body = format!("{{\"username\":\"erin\",\"password\":\"{password}\",\"label\":\"x\"}}");
        let reply = world.api("POST", "/api/v1/auth/token", None, Some(&body));
        assert_eq!(reply.status, 401, "{}", reply.text());
        assert_eq!(reply.json()["code"], "auth.invalid_credentials");
    }
    // The administrator's password works.
    let mut browser = world.browser();
    assert_eq!(browser.sign_in_with_password("admin", PASSWORD).status, 303);
    assert_eq!(browser.signed_in_as().as_deref(), Some("admin"));
}

#[test]
fn an_oauth2_provider_signs_a_linked_user_in_and_cannot_create_every_account() {
    let world = World::start();
    world
        .admin_cli(&["admin", "users", "create", "frank", "--role", "publisher"])
        .ok();
    world
        .idp
        .person(Person::new("sub-frank", 4242, "frank-at-the-provider", &[]));
    // Not linked: no account, whatever the login name is.
    let mut browser = world.browser();
    refused(
        &browser.sign_in("plain", "sub-frank"),
        403,
        "auth.no_account",
    );

    // Linked by the numeric id that the user-info address reports.
    world
        .admin_cli(&[
            "admin",
            "users",
            "link",
            "frank",
            "--provider",
            "plain",
            "--subject",
            "4242",
        ])
        .ok();
    let reply = browser.sign_in("plain", "sub-frank");
    assert_eq!(reply.status, 303, "{}", reply.text());
    assert_eq!(browser.signed_in_as().as_deref(), Some("frank"));
    // Plain OAuth has no nonce and no ID token; the code flow has PKCE.
    assert_eq!(world.idp.asked("nonce"), None);
    assert_eq!(world.idp.asked("scope").as_deref(), Some("read:user"));
    assert_eq!(
        world.idp.asked("code_challenge_method").as_deref(),
        Some("S256")
    );

    // `create_accounts = "always"` with it is a configuration error.
    let dir = tempfile::tempdir().unwrap();
    let text = hub_toml(
        dir.path(),
        8443,
        &oauth2_provider(
            "https://id.example.com",
            Path::new("/etc/secret"),
            "\"always\"",
        ),
    );
    let error = HubConfig::parse(&text).unwrap_err().to_string();
    assert!(error.contains("create_accounts"), "{error}");
    assert!(error.contains("oauth2"), "{error}");
    // A list of groups is allowed.
    let text = hub_toml(
        dir.path(),
        8443,
        &oauth2_provider(
            "https://id.example.com",
            Path::new("/etc/secret"),
            "[\"staff\"]",
        ),
    );
    HubConfig::parse(&text).unwrap();
}

#[test]
fn a_token_signed_with_a_key_the_hub_has_not_seen_causes_one_key_fetch_and_then_succeeds() {
    let world = World::start();
    world.idp.person(ada());
    assert_eq!(world.browser().sign_in("corp", "sub-ada").status, 303);
    assert_eq!(world.idp.key_fetches(), 1);
    // The keys are kept: a second sign-in fetches nothing.
    assert_eq!(world.browser().sign_in("corp", "sub-ada").status, 303);
    assert_eq!(world.idp.key_fetches(), 1);

    world.idp.rotate_key();
    let reply = world.browser().sign_in("corp", "sub-ada");
    assert_eq!(reply.status, 303, "{}", reply.text());
    assert_eq!(world.idp.key_fetches(), 2);

    // A token signed with a key that is published nowhere is refused, and
    // within a minute of the last fetch it causes no further one.
    world.idp.tamper(Tamper::UnpublishedKey);
    refused(
        &world.browser().sign_in("corp", "sub-ada"),
        400,
        "auth.provider_error",
    );
    refused(
        &world.browser().sign_in("corp", "sub-ada"),
        400,
        "auth.provider_error",
    );
    assert_eq!(world.idp.key_fetches(), 2);
    // A minute later the keys are fetched once more, and it is refused.
    world.clock.0.fetch_add(61_000, Ordering::Relaxed);
    refused(
        &world.browser().sign_in("corp", "sub-ada"),
        400,
        "auth.provider_error",
    );
    assert_eq!(world.idp.key_fetches(), 3);
}

// ----- G-1: the device flow -----

#[test]
fn the_device_flow_completes_after_code_entry_and_approval() {
    let world = World::start();
    world.idp.person(ada());
    let mut browser = world.browser();
    // The page needs a signed-in user.
    let anonymous = browser.get("/auth/device");
    assert_eq!(anonymous.status, 303);
    assert_eq!(
        anonymous.header("location"),
        Some("/auth/signin?return=%2Fauth%2Fdevice")
    );
    assert_eq!(browser.sign_in("corp", "sub-ada").status, 303);
    assert!(
        browser
            .get("/auth/device")
            .text()
            .contains("name=\"user_code\"")
    );

    // The server lists a provider, so the CLI signs in through the browser.
    let login = CliLogin::start(
        &world.dir.path().join("cli").join("ada"),
        &world.origin(),
        &["--label", "ada's laptop"],
    );
    assert!(
        login
            .printed
            .contains(&format!("{}/auth/device", world.origin())),
        "{}",
        login.printed
    );
    assert_eq!(login.user_code.len(), 9, "{}", login.user_code);

    // Typing the code grants nothing; it shows what is asking.
    let typed = login.user_code.to_lowercase().replace('-', " ");
    let page = browser.post("/auth/device", &[("user_code", &typed)]);
    assert_eq!(page.status, 200, "{}", page.text());
    let text = page.text();
    assert!(text.contains("ada&#39;s laptop"), "{text}");
    assert!(text.contains("supplied by the requester"), "{text}");
    assert!(text.contains("<dd>127.0.0.1</dd>"), "{text}");
    for scope in ["read:", "deploy:", "run:"] {
        assert!(text.contains(&format!("<dd>{scope}")), "{scope}: {text}");
    }
    assert!(!text.contains("<dd>admin:"), "{text}");
    assert!(text.contains("<dd>ada</dd>"), "{text}");
    assert!(
        text.contains("value=\"approve\"") && text.contains("value=\"deny\""),
        "{text}"
    );
    let pending = world.runtime.block_on(async {
        let ada = world.app.store.user_by_name("ada").await.unwrap().unwrap();
        world.app.store.list_tokens(Some(ada.id)).await.unwrap()
    });
    assert!(pending.is_empty(), "nothing is granted before Approve");

    let approved = browser.post(
        "/auth/device",
        &[("user_code", &login.user_code), ("action", "approve")],
    );
    assert_eq!(approved.status, 200, "{}", approved.text());
    assert!(
        approved.text().contains("The sign-in is approved"),
        "{}",
        approved.text()
    );

    let user_code = login.user_code.clone();
    let done = login.finish();
    assert_eq!(done.code, 0, "{}", done.all());
    assert!(done.stdout.contains("as ada."), "{}", done.all());
    // The token is the user's, valid for 30 days, with the three scopes.
    let whoami = run(
        cli_command(&world.dir.path().join("cli").join("ada"), &["whoami"]),
        None,
    )
    .ok();
    assert!(whoami.stdout.contains("user:    ada"), "{}", whoami.stdout);
    let tokens = world.runtime.block_on(async {
        let ada = world.app.store.user_by_name("ada").await.unwrap().unwrap();
        world.app.store.list_tokens(Some(ada.id)).await.unwrap()
    });
    assert_eq!(tokens.len(), 1);
    let mut scopes = tokens[0].scopes.clone();
    scopes.sort();
    assert_eq!(scopes, ["deploy", "read", "run"]);
    assert_eq!(tokens[0].label, "ada's laptop");
    let life = tokens[0].expires_at - tokens[0].created_at;
    // The two times are read from the clock one after the other.
    assert!((life - 30 * 24 * 60 * 60 * 1000).abs() < 1000, "{life}");
    // The code is used up: the page knows it no more.
    let again = browser.post("/auth/device", &[("user_code", &user_code)]);
    assert_eq!(again.status, 400, "{}", again.text());
}

#[test]
fn deny_yields_access_denied_at_the_cli() {
    let world = World::start();
    world.idp.person(ada());
    let mut browser = world.browser();
    assert_eq!(browser.sign_in("corp", "sub-ada").status, 303);
    let login = CliLogin::start(
        &world.dir.path().join("cli").join("ada"),
        &world.origin(),
        &["--label", "ada's laptop"],
    );
    let denied = browser.post(
        "/auth/device",
        &[("user_code", &login.user_code), ("action", "deny")],
    );
    assert_eq!(denied.status, 200, "{}", denied.text());
    assert!(
        denied.text().contains("Nothing was granted"),
        "{}",
        denied.text()
    );
    let done = login.finish();
    assert_ne!(done.code, 0, "{}", done.all());
    assert!(done.all().contains("access_denied"), "{}", done.all());
    let config = world.dir.path().join("cli").join("ada").join("config.toml");
    assert!(
        !std::fs::read_to_string(config)
            .unwrap_or_default()
            .contains("token ="),
        "no token is stored"
    );
    let tokens = world.runtime.block_on(async {
        let ada = world.app.store.user_by_name("ada").await.unwrap().unwrap();
        world.app.store.list_tokens(Some(ada.id)).await.unwrap()
    });
    assert!(tokens.is_empty());
    // The answer of the grant itself.
    let (device_code, user_code) = world.device_start(None);
    browser.post(
        "/auth/device",
        &[("user_code", &user_code), ("action", "deny")],
    );
    let poll = world.device_poll(&device_code);
    assert_eq!(poll.status, 400);
    assert_eq!(poll.json()["error"], "access_denied");
}

#[test]
fn five_wrong_codes_delay_the_user() {
    let world = World::start();
    world.idp.person(ada());
    let mut browser = world.browser();
    assert_eq!(browser.sign_in("corp", "sub-ada").status, 303);
    let (_, user_code) = world.device_start(None);
    for attempt in 1..=5 {
        let reply = browser.post("/auth/device", &[("user_code", "ZZZZ-ZZZZ")]);
        assert_eq!(reply.status, 400, "attempt {attempt}: {}", reply.text());
        assert!(reply.text().contains("No sign-in is waiting for this code"));
    }
    // The sixth must wait, and so must the right code.
    let reply = browser.post("/auth/device", &[("user_code", "ZZZZ-ZZZZ")]);
    assert_eq!(reply.status, 429, "{}", reply.text());
    assert!(reply.text().contains("Wait"), "{}", reply.text());
    let reply = browser.post("/auth/device", &[("user_code", &user_code)]);
    assert_eq!(reply.status, 429, "{}", reply.text());
    let reply = browser.post(
        "/auth/device",
        &[("user_code", &user_code), ("action", "approve")],
    );
    assert_eq!(reply.status, 429, "{}", reply.text());
    // The delay grows as it does for failed sign-ins: after it has
    // passed, the right code is taken.
    world.clock.0.fetch_add(5 * 60 * 1000, Ordering::Relaxed);
    let reply = browser.post("/auth/device", &[("user_code", &user_code)]);
    assert_eq!(reply.status, 200, "{}", reply.text());
    // Another user at the same address was never delayed.
    world
        .idp
        .person(Person::new("sub-zoe", 1009, "zoe", &["data-team"]));
    let mut other = world.browser();
    assert_eq!(other.sign_in("corp", "sub-zoe").status, 303);
    assert_eq!(
        other
            .post("/auth/device", &[("user_code", &user_code)])
            .status,
        200
    );
}

#[test]
fn the_device_form_posted_from_another_origin_is_refused() {
    let world = World::start();
    world.idp.person(ada());
    let mut browser = world.browser();
    assert_eq!(browser.sign_in("corp", "sub-ada").status, 303);
    let (device_code, user_code) = world.device_start(None);
    for action in ["approve", "deny"] {
        let body = form_encode(&[("user_code", &user_code), ("action", action)]);
        for origin in ["https://evil.example", "null", "http://localhost:1"] {
            let reply = browser.request("POST", "/auth/device", Some(origin), Some(&body));
            assert_eq!(reply.status, 403, "{origin}: {}", reply.text());
            assert_eq!(reply.json()["code"], "auth.origin_refused");
        }
    }
    // Nothing was decided.
    assert_eq!(
        world.device_poll(&device_code).json()["error"],
        "authorization_pending"
    );
}

#[test]
fn an_expired_code_yields_expired_token() {
    let world = World::start();
    world.idp.person(ada());
    let mut browser = world.browser();
    assert_eq!(browser.sign_in("corp", "sub-ada").status, 303);
    let (device_code, user_code) = world.device_start(None);
    assert_eq!(
        world.device_poll(&device_code).json()["error"],
        "authorization_pending"
    );
    world.clock.0.fetch_add(10 * 60 * 1000, Ordering::Relaxed);
    let poll = world.device_poll(&device_code);
    assert_eq!(poll.status, 400);
    assert_eq!(poll.json()["error"], "expired_token");
    // It cannot be approved any more either.
    let reply = browser.post(
        "/auth/device",
        &[("user_code", &user_code), ("action", "approve")],
    );
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert_eq!(
        world.device_poll(&device_code).json()["error"],
        "expired_token"
    );
}

#[test]
fn polling_twice_as_fast_as_the_interval_yields_slow_down() {
    let world = World::start();
    let (device_code, _) = world.device_start(None);
    assert_eq!(
        world.device_poll(&device_code).json()["error"],
        "authorization_pending"
    );
    // Half the interval later.
    world.clock.0.fetch_add(2_500, Ordering::Relaxed);
    let poll = world.device_poll(&device_code);
    assert_eq!(poll.status, 400);
    assert_eq!(poll.json()["error"], "slow_down");
    // The interval counts from the last poll, the one that came too soon.
    world.clock.0.fetch_add(2_600, Ordering::Relaxed);
    assert_eq!(world.device_poll(&device_code).json()["error"], "slow_down");
    world.clock.0.fetch_add(5_000, Ordering::Relaxed);
    assert_eq!(
        world.device_poll(&device_code).json()["error"],
        "authorization_pending"
    );
}

#[test]
fn a_device_code_cannot_be_redeemed_twice() {
    let world = World::start();
    world.idp.person(ada());
    let mut browser = world.browser();
    assert_eq!(browser.sign_in("corp", "sub-ada").status, 303);
    let (device_code, user_code) = world.device_start(None);
    let approved = browser.post(
        "/auth/device",
        &[("user_code", &user_code), ("action", "approve")],
    );
    assert_eq!(approved.status, 200, "{}", approved.text());
    let first = world.device_poll(&device_code);
    assert_eq!(first.status, 200, "{}", first.text());
    let token = first.json()["token"].as_str().unwrap().to_owned();
    assert_eq!(first.json()["user"], "ada");
    assert_eq!(
        world
            .api("GET", "/api/v1/users/me", Some(&token), None)
            .status,
        200
    );
    for wait in [0, 6_000] {
        world.clock.0.fetch_add(wait, Ordering::Relaxed);
        let again = world.device_poll(&device_code);
        assert_eq!(again.status, 400, "{}", again.text());
        assert_eq!(again.json()["error"], "expired_token");
        assert!(again.json().get("token").is_none());
    }
    let tokens = world.runtime.block_on(async {
        let ada = world.app.store.user_by_name("ada").await.unwrap().unwrap();
        world.app.store.list_tokens(Some(ada.id)).await.unwrap()
    });
    assert_eq!(tokens.len(), 1);
}

const WITH_ADMIN: &str = "[\"read\",\"deploy\",\"run\",\"admin\"]";

#[test]
fn the_admin_scope_is_refused_for_a_user_without_the_role() {
    let world = World::start();
    world.idp.person(ada());
    let mut browser = world.browser();
    assert_eq!(browser.sign_in("corp", "sub-ada").status, 303);
    let (device_code, user_code) = world.device_start(Some(WITH_ADMIN));
    let page = browser.post("/auth/device", &[("user_code", &user_code)]);
    assert_eq!(page.status, 200);
    assert!(page.text().contains("<dd>admin:"), "{}", page.text());
    assert!(page.text().contains("cannot grant"), "{}", page.text());
    assert!(
        !page.text().contains("value=\"approve\""),
        "{}",
        page.text()
    );
    // Posting Approve all the same grants nothing.
    let reply = browser.post(
        "/auth/device",
        &[("user_code", &user_code), ("action", "approve")],
    );
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert_eq!(
        world.device_poll(&device_code).json()["error"],
        "authorization_pending"
    );
}

#[test]
fn the_admin_scope_needs_a_new_provider_sign_in_and_an_old_one_is_refused() {
    let world = World::start();
    // An administrator whose account comes from the provider.
    world
        .idp
        .person(Person::new("sub-root", 1010, "root", &["data-team"]));
    let mut browser = world.browser();
    assert_eq!(browser.sign_in("corp", "sub-root").status, 303);
    world
        .admin_cli(&["admin", "users", "update", "root", "--role", "admin"])
        .ok();
    let (device_code, user_code) = world.device_start(Some(WITH_ADMIN));
    let page = browser.post("/auth/device", &[("user_code", &user_code)]);
    assert!(
        page.text().contains("sign in again at Example Corp"),
        "{}",
        page.text()
    );

    let approve = |browser: &mut Browser| -> String {
        let reply = browser.post(
            "/auth/device",
            &[("user_code", &user_code), ("action", "approve")],
        );
        assert_eq!(reply.status, 200, "{}", reply.text());
        let text = reply.text();
        assert!(text.contains("Nothing is granted yet"), "{text}");
        let (_, rest) = text.split_once("<a class=\"choice\" href=\"").unwrap();
        rest.split_once('"').unwrap().0.replace("&amp;", "&")
    };

    // Approve grants nothing by itself: it sends the user to the provider,
    // which is asked to sign them in again.
    let address = approve(&mut browser);
    assert_eq!(
        world.device_poll(&device_code).json()["error"],
        "authorization_pending"
    );
    // The provider answers with a sign-in that is ten minutes old.
    world.idp.signed_in_seconds_ago(Some(600));
    let callback = browser.at_provider(&address, "sub-root");
    assert_eq!(world.idp.asked("prompt").as_deref(), Some("login"));
    assert_eq!(world.idp.asked("max_age").as_deref(), Some("0"));
    let reply = browser.get(&callback);
    refused(&reply, 403, "auth.forbidden");
    world.clock.0.fetch_add(6_000, Ordering::Relaxed);
    assert_eq!(
        world.device_poll(&device_code).json()["error"],
        "authorization_pending"
    );

    // Someone else signing in at the provider approves nothing either.
    world.idp.person(ada());
    world.idp.signed_in_seconds_ago(None);
    let address = approve(&mut browser);
    let callback = browser.at_provider(&address, "sub-ada");
    refused(&browser.get(&callback), 403, "auth.forbidden");
    world.clock.0.fetch_add(6_000, Ordering::Relaxed);
    assert_eq!(
        world.device_poll(&device_code).json()["error"],
        "authorization_pending"
    );

    // A sign-in made just now is accepted.
    let address = approve(&mut browser);
    let callback = browser.at_provider(&address, "sub-root");
    let reply = browser.get(&callback);
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert!(
        reply.text().contains("The sign-in is approved"),
        "{}",
        reply.text()
    );
    world.clock.0.fetch_add(6_000, Ordering::Relaxed);
    let poll = world.device_poll(&device_code);
    assert_eq!(poll.status, 200, "{}", poll.text());
    let scopes = poll.json()["scopes"].to_string();
    assert!(scopes.contains("admin"), "{scopes}");
    let token = poll.json()["token"].as_str().unwrap().to_owned();
    assert_eq!(
        world.api("GET", "/api/v1/users", Some(&token), None).status,
        200
    );
    // The browser is still signed in as before: no session was replaced.
    assert_eq!(browser.signed_in_as().as_deref(), Some("root"));
}

#[test]
fn an_administrator_with_a_local_password_grants_the_admin_scope_by_typing_it_again() {
    let world = World::start();
    let mut browser = world.browser();
    assert_eq!(browser.sign_in_with_password("admin", PASSWORD).status, 303);
    let (device_code, user_code) = world.device_start(Some(WITH_ADMIN));
    let page = browser.post("/auth/device", &[("user_code", &user_code)]);
    assert!(page.text().contains("name=\"password\""), "{}", page.text());
    // Without the password, and with a wrong one, nothing is granted.
    let reply = browser.post(
        "/auth/device",
        &[("user_code", &user_code), ("action", "approve")],
    );
    assert_eq!(reply.status, 401, "{}", reply.text());
    let reply = browser.post(
        "/auth/device",
        &[
            ("user_code", &user_code),
            ("action", "approve"),
            ("password", "not the password!"),
        ],
    );
    assert_eq!(reply.status, 401, "{}", reply.text());
    assert_eq!(
        world.device_poll(&device_code).json()["error"],
        "authorization_pending"
    );
    let reply = browser.post(
        "/auth/device",
        &[
            ("user_code", &user_code),
            ("action", "approve"),
            ("password", PASSWORD),
        ],
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    world.clock.0.fetch_add(6_000, Ordering::Relaxed);
    let poll = world.device_poll(&device_code);
    assert_eq!(poll.status, 200, "{}", poll.text());
    assert!(poll.json()["scopes"].to_string().contains("admin"));
}

// ----- G-2 -----

#[test]
fn with_the_provider_stopped_the_local_administrator_signs_in_and_sessions_keep_working() {
    let world = World::start();
    world.idp.person(ada());
    let mut ada_browser = world.browser();
    assert_eq!(ada_browser.sign_in("corp", "sub-ada").status, 303);
    let (device_code, user_code) = world.device_start(None);
    ada_browser.post(
        "/auth/device",
        &[("user_code", &user_code), ("action", "approve")],
    );
    let token = world.device_poll(&device_code).json()["token"]
        .as_str()
        .unwrap()
        .to_owned();

    world.idp.stop();
    std::thread::sleep(Duration::from_millis(200));
    // What the Hub read from the provider seconds ago counts as just read.
    world.clock.0.fetch_add(6_000, Ordering::Relaxed);

    // The local administrator signs in.
    let mut admin = world.browser();
    assert_eq!(admin.sign_in_with_password("admin", PASSWORD).status, 303);
    assert_eq!(admin.signed_in_as().as_deref(), Some("admin"));
    // A provider sign-in says what is wrong, and names the provider.
    let reply = world.browser().get("/auth/signin/corp");
    refused(&reply, 503, "auth.provider_unavailable");
    assert!(reply.text().contains("Example Corp"), "{}", reply.text());
    // An existing session and an existing token still work.
    assert_eq!(ada_browser.signed_in_as().as_deref(), Some("ada"));
    assert_eq!(
        world
            .api("GET", "/api/v1/users/me", Some(&token), None)
            .status,
        200
    );
}

// ----- limits and corner cases found in review -----

#[test]
fn a_slow_provider_does_not_hold_up_the_callbacks_of_other_sign_ins() {
    let world = World::start();
    world.idp.person(ada());
    let mut browser = world.browser();
    let callback = browser.go_to_provider_and_back("corp", "sub-ada", "/");
    assert_eq!(world.idp.discovery_fetches(), 1);
    // A start seconds later asks the provider nothing.
    world
        .browser()
        .go_to_provider_and_back("corp", "sub-ada", "/");
    assert_eq!(world.idp.discovery_fetches(), 1);

    // Later the provider is asked again, and it answers slowly.
    world.clock.0.fetch_add(6_000, Ordering::Relaxed);
    world.idp.slow_discovery(3_000);
    let (port, host) = (world.port, world.host());
    std::thread::scope(|scope| {
        let slow = scope.spawn(|| {
            let began = std::time::Instant::now();
            let reply = http(port, "GET", &host, "/auth/signin/corp", &[], None);
            (reply.status, began.elapsed())
        });
        std::thread::sleep(Duration::from_millis(300));
        // Meanwhile the sign-in that is under way completes.
        let began = std::time::Instant::now();
        let reply = browser.get(&callback);
        assert_eq!(reply.status, 303, "{}", reply.text());
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "the callback waited for the provider's configuration: {:?}",
            began.elapsed()
        );
        let (status, took) = slow.join().unwrap();
        assert_eq!(status, 302);
        assert!(took >= Duration::from_millis(2_500), "{took:?}");
    });
    assert_eq!(world.idp.discovery_fetches(), 2);
}

#[test]
fn one_address_starts_a_bounded_number_of_sign_ins_a_minute() {
    let world = World::start();
    for n in 1..=300 {
        let reply = world.browser().get("/auth/signin/corp");
        assert_eq!(reply.status, 302, "start {n}: {}", reply.text());
    }
    let reply = world.browser().get("/auth/signin/corp");
    refused(&reply, 429, "auth.throttled");
    // The plain OAuth provider, which is asked nothing at a start, counts
    // the same.
    refused(
        &world.browser().get("/auth/signin/plain"),
        429,
        "auth.throttled",
    );
    // However many starts, the provider was asked a few times at most.
    assert!(
        world.idp.discovery_fetches() <= 3,
        "{}",
        world.idp.discovery_fetches()
    );
    // The sign-in page and local sign-in are not held up.
    let mut admin = world.browser();
    assert_eq!(admin.get("/auth/signin").status, 200);
    assert_eq!(admin.sign_in_with_password("admin", PASSWORD).status, 303);
    // A minute later the address may start again.
    world.clock.0.fetch_add(60_000, Ordering::Relaxed);
    assert_eq!(world.browser().get("/auth/signin/corp").status, 302);
}

#[test]
fn a_right_code_between_wrong_ones_does_not_spare_the_user_the_delay() {
    let world = World::start();
    world.idp.person(ada());
    let mut browser = world.browser();
    assert_eq!(browser.sign_in("corp", "sub-ada").status, 303);
    // The user's own request, which they look up again and again.
    let (_, own) = world.device_start(None);
    for guess in 1..=5 {
        let reply = browser.post("/auth/device", &[("user_code", "ZZZZ-ZZZZ")]);
        assert_eq!(reply.status, 400, "guess {guess}: {}", reply.text());
        let reply = browser.post("/auth/device", &[("user_code", &own)]);
        if guess < 5 {
            assert_eq!(reply.status, 200, "after guess {guess}: {}", reply.text());
        } else {
            // Five wrong codes were typed: now the user waits, as without
            // the right ones in between.
            assert_eq!(reply.status, 429, "{}", reply.text());
        }
    }
    let reply = browser.post("/auth/device", &[("user_code", "ZZZZ-ZZZY")]);
    assert_eq!(reply.status, 429, "{}", reply.text());

    // A decision does not clear the count either: a user could start
    // and decide sign-ins of their own to buy five more guesses each
    // time.
    world.clock.0.fetch_add(5 * 60 * 1000, Ordering::Relaxed);
    let reply = browser.post("/auth/device", &[("user_code", &own), ("action", "deny")]);
    assert_eq!(reply.status, 200, "{}", reply.text());
    let reply = browser.post("/auth/device", &[("user_code", "ZZZZ-ZZZZ")]);
    assert_eq!(reply.status, 429, "{}", reply.text());
    // The session is now five minutes old; a new sign-in approves (DB-23).
    let again = browser.sign_in("corp", "sub-ada");
    assert_eq!(again.status, 303, "{}", again.text());
    world.clock.0.fetch_add(5_000, Ordering::Relaxed);
    let (_, second) = world.device_start(None);
    let reply = browser.post(
        "/auth/device",
        &[("user_code", &second), ("action", "approve")],
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    let reply = browser.post("/auth/device", &[("user_code", "ZZZZ-ZZZZ")]);
    assert_eq!(reply.status, 429, "{}", reply.text());
    // Ten minutes after the wrong codes the delay still holds. (The
    // approval above needed a session of the last five minutes, so it
    // could not be made at this later time.)
    world.clock.0.fetch_add(5 * 60 * 1000, Ordering::Relaxed);
    let reply = browser.post("/auth/device", &[("user_code", "ZZZZ-ZZZZ")]);
    assert_eq!(reply.status, 429, "{}", reply.text());
}

#[test]
fn a_token_that_only_starts_runs_does_not_manage_tokens() {
    let world = World::start();
    let create = |token: &str, scopes: &str| {
        world.api(
            "POST",
            "/api/v1/tokens",
            Some(token),
            Some(&format!(
                "{{\"label\":\"made in a test\",\"scopes\":{scopes}}}"
            )),
        )
    };
    let made = |scopes: &str| -> (String, String) {
        let reply = create(&world.admin, scopes);
        assert_eq!(reply.status, 201, "{}", reply.text());
        let json = reply.json();
        (
            json["value"].as_str().unwrap().to_owned(),
            json["id"].as_str().unwrap().to_owned(),
        )
    };
    let (other, other_id) = made("[\"read\"]");
    for scopes in [
        "[\"run\"]",
        "[\"run:reports\"]",
        "[\"run\",\"run:reports\"]",
        "[\"run\",\"deploy:reports\"]",
    ] {
        let (run, _) = made(scopes);
        // It cannot list its owner's tokens, make one, or revoke one.
        let listed = world.api("GET", "/api/v1/tokens", Some(&run), None);
        assert_eq!(listed.status, 403, "{scopes}: {}", listed.text());
        assert_eq!(listed.json()["code"], "auth.forbidden");
        assert_eq!(create(&run, "[\"run\"]").status, 403, "{scopes}");
        assert_eq!(create(&run, "[\"read\"]").status, 403, "{scopes}");
        let revoked = world.api(
            "DELETE",
            &format!("/api/v1/tokens/{other_id}"),
            Some(&run),
            None,
        );
        assert_eq!(revoked.status, 403, "{scopes}: {}", revoked.text());
    }
    // An unlimited `run` token still reads what its user may read.
    let (run, _) = made("[\"run\"]");
    assert_eq!(
        world
            .api("GET", "/api/v1/users/me", Some(&run), None)
            .status,
        200
    );
    assert_eq!(
        world.api("GET", "/api/v1/spaces", Some(&run), None).status,
        200
    );
    // The other token was not revoked.
    assert_eq!(
        world
            .api("GET", "/api/v1/users/me", Some(&other), None)
            .status,
        200
    );

    // As in stage 1: `read`, and `deploy` for every space, manage tokens;
    // `deploy` for one space does not.
    for scopes in ["[\"read\"]", "[\"deploy\"]", "[\"read\",\"run\"]"] {
        let (token, _) = made(scopes);
        let listed = world.api("GET", "/api/v1/tokens", Some(&token), None);
        assert_eq!(listed.status, 200, "{scopes}: {}", listed.text());
    }
    let (limited, _) = made("[\"deploy:reports\"]");
    assert_eq!(
        world
            .api("GET", "/api/v1/tokens", Some(&limited), None)
            .status,
        403
    );
    // A `deploy` token cannot make a `run` token: it lacks the scope.
    let (deploy, _) = made("[\"deploy\"]");
    assert_eq!(create(&deploy, "[\"run\"]").status, 403);
    assert_eq!(create(&deploy, "[\"deploy\"]").status, 201);
}

#[test]
fn a_local_group_cannot_take_the_name_of_a_providers_group() {
    let world = World::start();
    world.idp.person(ada());
    assert_eq!(world.browser().sign_in("corp", "sub-ada").status, 303);
    assert_eq!(world.groups_of("ada"), ["analysts", "traders"]);

    // An administrator may delete a provider's group.
    world
        .admin_cli(&["admin", "groups", "delete", "analysts", "-y"])
        .ok();
    assert_eq!(world.groups_of("ada"), ["traders"]);
    // Its name stays the provider's: no local group can take it.
    let refused = world.admin_cli(&["admin", "groups", "create", "analysts"]);
    assert_ne!(refused.code, 0, "{}", refused.all());
    assert!(
        refused.all().contains("conflict.name_taken"),
        "{}",
        refused.all()
    );
    assert!(
        refused.all().contains("sign-in provider `corp`"),
        "{}",
        refused.all()
    );
    // Nor one that was never created (`other-traders` is of the provider
    // `other`, which nobody signed in through).
    let refused = world.admin_cli(&["admin", "groups", "create", "other-traders"]);
    assert_ne!(refused.code, 0, "{}", refused.all());
    // Another name is free.
    world
        .admin_cli(&["admin", "groups", "create", "locals"])
        .ok();
    // The next sign-in makes the provider's group again.
    assert_eq!(world.browser().sign_in("corp", "sub-ada").status, 303);
    assert_eq!(world.groups_of("ada"), ["analysts", "traders"]);
}

#[test]
fn a_group_conflict_found_at_sign_in_fails_that_sign_in_and_not_the_provider() {
    use openseat_store::repo::GroupRepo;
    let world = World::start();
    world.idp.person(ada());
    assert_eq!(world.browser().sign_in("corp", "sub-ada").status, 303);
    // A local group under a name of the map, as a database from before
    // the rule, or one changed by hand, could hold.
    let squatter = world.runtime.block_on(async {
        let store = &world.app.store;
        let taken = store.group_by_name("analysts").await.unwrap().unwrap();
        store.delete_group(taken.id, taken.revision).await.unwrap();
        let now = world.clock.now();
        let group = openseat_store::model::Group {
            id: openseat_types::id::GroupId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            name: "analysts".to_owned(),
            source: openseat_store::model::LOCAL_SOURCE.to_owned(),
        };
        store.insert_group(&group).await.unwrap();
        group
    });
    let reply = world.browser().sign_in("corp", "sub-ada");
    refused(&reply, 503, "auth.provider_misconfigured");
    assert!(
        world
            .event_kinds()
            .contains(&"sign_in.group_conflict".to_owned())
    );
    // Nobody was put into the local group.
    let members = world
        .runtime
        .block_on(world.app.store.list_group_members(squatter.id))
        .unwrap();
    assert!(members.is_empty());
    // The provider is still offered, and a sign-in that reports no groups,
    // for which nothing is compared, succeeds.
    let meta = world.api("GET", "/api/v1/meta", None, None).json();
    assert_eq!(meta["providers"][0]["id"], "corp");
    let mut silent = ada();
    silent.groups = None;
    world.idp.person(silent);
    assert_eq!(world.browser().sign_in("corp", "sub-ada").status, 303);
    world.idp.person(ada());

    // With the group gone, sign-in works again, without a restart.
    world
        .runtime
        .block_on(world.app.store.delete_group(squatter.id, squatter.revision))
        .unwrap();
    assert_eq!(world.browser().sign_in("corp", "sub-ada").status, 303);
    assert_eq!(world.groups_of("ada"), ["analysts", "traders"]);
}

/// B14: attaching, detaching, approving, switching self-access on and
/// setting a source each refuse a sign-in older than 15 minutes.
#[test]
fn each_action_of_b14_refuses_a_sign_in_older_than_15_minutes() {
    let world = World::start();
    let made = world.api(
        "POST",
        "/api/v1/spaces",
        Some(&world.admin),
        Some(r#"{"name":"b14","type":"fastapi"}"#),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let made = world.api(
        "POST",
        "/api/v1/integrations",
        Some(&world.admin),
        Some(
            r#"{"name":"gh","template":"github","kind":"user","client_id":"c","client_secret":"a secret of the test","scopes":["repo"]}"#,
        ),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let attach = |token: &str| {
        world.api(
            "PUT",
            "/api/v1/spaces/b14/integrations/gh",
            Some(token),
            Some(r#"{"as":"viewer"}"#),
        )
    };
    let fresh = attach(&world.admin);
    assert_eq!(fresh.status, 200, "{}", fresh.text());

    // A sign-in made 16 minutes ago.
    world
        .clock
        .0
        .store(-16 * 60 * 1000, std::sync::atomic::Ordering::Relaxed);
    let old = world.runtime.block_on(async {
        let request = TokenRequest {
            username: "admin".to_owned(),
            password: PASSWORD.to_owned(),
            label: "old".to_owned(),
            admin: true,
            provider: None,
        };
        world
            .app
            .auth
            .exchange_password(&request, [127, 0, 0, 1].into())
            .await
            .unwrap()
            .token
    });
    world.clock.0.store(0, std::sync::atomic::Ordering::Relaxed);
    let revision = world.api("GET", "/api/v1/spaces/b14", Some(&old), None);
    assert_eq!(revision.status, 200, "{}", revision.text());
    let revision = revision.json()["revision"].to_string();
    let bearer = format!("Bearer {old}");
    let refused = [
        ("attach", attach(&old)),
        (
            "detach",
            world.api(
                "DELETE",
                "/api/v1/spaces/b14/integrations/gh",
                Some(&old),
                None,
            ),
        ),
        (
            "approve",
            world.api(
                "POST",
                "/api/v1/spaces/b14/owner-approval",
                Some(&old),
                Some(r#"{"state":"x"}"#),
            ),
        ),
        (
            "self-access",
            http(
                world.port,
                "PATCH",
                &world.host(),
                "/api/v1/spaces/b14",
                &[
                    ("Authorization", bearer.as_str()),
                    ("If-Match", revision.as_str()),
                    ("Content-Type", "application/json"),
                ],
                Some(br#"{"self_access":true}"#),
            ),
        ),
        (
            "source",
            world.api(
                "PUT",
                "/api/v1/spaces/b14/source",
                Some(&old),
                Some(r#"{"integration":"gh","repository":"acme/app","ref":"main","path":""}"#),
            ),
        ),
    ];
    for (what, reply) in refused {
        assert_eq!(
            (
                reply.status,
                reply.json()["code"].as_str().map(str::to_owned)
            ),
            (403, Some("auth.recent_signin_required".to_owned())),
            "{what}: {}",
            reply.text()
        );
        assert!(reply.text().contains("more than 15 minutes old"), "{what}");
    }
    // Nothing changed: still attached.
    let listed = world.api("GET", "/api/v1/spaces/b14/integrations", Some(&old), None);
    assert_eq!(listed.json()[0]["as"], "viewer", "{}", listed.text());
}

#[test]
#[cfg(feature = "connect")]
fn a_connect_token_from_the_account_page_needs_a_new_provider_sign_in() {
    let world = World::start_with("", |issuer, secret| {
        format!(
            "{}[extensions.connect]\nenabled = true\n",
            oidc_provider("corp", issuer, secret)
        )
    });
    world.idp.person(ada());
    let mut browser = world.browser();
    // Signed in 16 minutes ago, by the Hub's clock.
    world.clock.0.fetch_add(-16 * 60_000, Ordering::Relaxed);
    assert_eq!(browser.sign_in("corp", "sub-ada").status, 303);
    world.clock.0.fetch_add(16 * 60_000, Ordering::Relaxed);

    let sign_in_again = |browser: &mut Browser| -> String {
        // The form page offers the sign-in again as a button; no GET starts
        // a sign-in at the provider.
        let reply = browser.get("/auth/account/connect-tokens/new");
        assert_eq!(reply.status, 200, "{}", reply.text());
        let text = reply.text();
        assert!(text.contains("Sign in again at Example Corp"), "{text}");
        assert!(!text.contains("name=\"expires\""), "{text}");
        assert!(!browser.jar.has("openseat_flow"));
        let reply = browser.post("/auth/account/tokens/sign-in-again", &[("to", "connect")]);
        assert_eq!(reply.status, 200, "{}", reply.text());
        let text = reply.text();
        assert!(text.contains("Continue to sign in again"), "{text}");
        assert!(browser.jar.has("openseat_flow"));
        let (_, rest) = text.split_once("<a class=\"choice\" href=\"").unwrap();
        rest.split_once('"').unwrap().0.replace("&amp;", "&")
    };

    // The provider is asked to sign the person in again; an answer that
    // shows an old sign-in makes no session.
    let address = sign_in_again(&mut browser);
    world.idp.signed_in_seconds_ago(Some(600));
    let callback = browser.at_provider(&address, "sub-ada");
    assert_eq!(world.idp.asked("prompt").as_deref(), Some("login"));
    assert_eq!(world.idp.asked("max_age").as_deref(), Some("0"));
    refused(&browser.get(&callback), 403, "auth.forbidden");

    // A sign-in made just now leads back to the form.
    world.idp.signed_in_seconds_ago(None);
    let address = sign_in_again(&mut browser);
    let callback = browser.at_provider(&address, "sub-ada");
    let reply = browser.get(&callback);
    assert_eq!(reply.status, 303, "{}", reply.text());
    assert_eq!(
        reply.header("location"),
        Some("/auth/account/connect-tokens/new")
    );
    let form = browser.get("/auth/account/connect-tokens/new");
    assert_eq!(form.status, 200, "{}", form.text());
    assert!(form.text().contains("name=\"expires\""), "{}", form.text());

    // An ordinary sign-in at the provider does not ask it to sign in again,
    // and is not a recent sign-in, although the provider says it signed
    // the person in just now: the form asks again.
    let mut other = world.browser();
    assert_eq!(other.sign_in("corp", "sub-ada").status, 303);
    assert_eq!(world.idp.asked("prompt"), None);
    sign_in_again(&mut other);
}

/// The start of `openseat login`, or of `openseat login --fresh`.
#[cfg(feature = "connect")]
fn device_start_fresh(world: &World, fresh: bool) -> (String, String) {
    let body = format!("{{\"label\":\"build server\",\"fresh\":{fresh}}}");
    let reply = world.api("POST", "/api/v1/auth/device", None, Some(&body));
    assert_eq!(reply.status, 200, "{}", reply.text());
    let json = reply.json();
    (
        json["device_code"].as_str().unwrap().to_owned(),
        json["user_code"].as_str().unwrap().to_owned(),
    )
}

/// The token of an approved device code, after the polling interval.
#[cfg(feature = "connect")]
fn device_token(world: &World, device_code: &str) -> String {
    world.clock.0.fetch_add(6_000, Ordering::Relaxed);
    let poll = world.device_poll(device_code);
    assert_eq!(poll.status, 200, "{}", poll.text());
    poll.json()["token"].as_str().unwrap().to_owned()
}

/// A token of Posit Connect's form, made with `token` (B14 and §7).
#[cfg(feature = "connect")]
fn connect_token_with(world: &World, token: &str) -> Reply {
    world.api(
        "POST",
        "/api/v1/tokens",
        Some(token),
        Some(r#"{"label":"k","form":"connect"}"#),
    )
}

#[test]
#[cfg(feature = "connect")]
fn a_device_token_is_recent_only_when_its_approval_proved_a_recent_sign_in() {
    let world = World::start_with("", |issuer, secret| {
        format!(
            "{}[extensions.connect]\nenabled = true\n",
            oidc_provider("corp", issuer, secret)
        )
    });
    // A space with an integration: attaching it is an action of B14.
    let made = world.api(
        "POST",
        "/api/v1/spaces",
        Some(&world.admin),
        Some(r#"{"name":"b14","type":"fastapi"}"#),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let made = world.api(
        "POST",
        "/api/v1/integrations",
        Some(&world.admin),
        Some(
            r#"{"name":"gh","template":"github","kind":"user","client_id":"c","client_secret":"a secret of the test","scopes":["repo"]}"#,
        ),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let attach = |token: &str| {
        world.api(
            "PUT",
            "/api/v1/spaces/b14/integrations/gh",
            Some(token),
            Some(r#"{"as":"viewer"}"#),
        )
    };
    let approve = |browser: &mut Browser, user_code: &str, password: Option<&str>| -> Reply {
        let mut form = vec![("user_code", user_code), ("action", "approve")];
        if let Some(password) = password {
            form.push(("password", password));
        }
        browser.post("/auth/device", &form)
    };

    // A browser session signed in with a password 16 minutes ago, as a
    // session cookie taken from someone's browser would be.
    world.clock.0.store(-16 * 60_000, Ordering::Relaxed);
    let mut old = world.browser();
    assert_eq!(old.sign_in_with_password("admin", PASSWORD).status, 303);
    world.clock.0.store(0, Ordering::Relaxed);
    // `openseat login` from a session older than five minutes: the page asks
    // for the password again (DB-23), and nothing is approved without it.
    let (device_code, user_code) = device_start_fresh(&world, false);
    let page = old.post("/auth/device", &[("user_code", &user_code)]);
    let text = page.text();
    assert!(text.contains("name=\"password\""), "{text}");
    assert!(text.contains("more than five minutes old"), "{text}");
    assert_eq!(approve(&mut old, &user_code, None).status, 401);
    assert_eq!(world.device_poll(&device_code).status, 400);
    let reply = approve(&mut old, &user_code, Some(PASSWORD));
    assert_eq!(reply.status, 200, "{}", reply.text());
    // The password typed was a proof of that moment: the token is recent.
    let token = device_token(&world, &device_code);
    assert_eq!(attach(&token).status, 200);
    assert_eq!(connect_token_with(&world, &token).status, 201);

    // `openseat login --fresh` from the same browser: the page asks for
    // the password, and the token is recent.
    let (device_code, user_code) = device_start_fresh(&world, true);
    let page = old.post("/auth/device", &[("user_code", &user_code)]);
    let text = page.text();
    assert!(text.contains("name=\"password\""), "{text}");
    assert!(
        text.contains("A recent sign-in, which this request asks for"),
        "{text}"
    );
    assert_eq!(approve(&mut old, &user_code, None).status, 401);
    assert_eq!(
        approve(&mut old, &user_code, Some("not the password!")).status,
        401
    );
    let reply = approve(&mut old, &user_code, Some(PASSWORD));
    assert_eq!(reply.status, 200, "{}", reply.text());
    let token = device_token(&world, &device_code);
    let reply = attach(&token);
    assert_eq!(reply.status, 200, "{}", reply.text());
    let reply = connect_token_with(&world, &token);
    assert_eq!(reply.status, 201, "{}", reply.text());

    // A session signed in just now approves a recent token without more.
    let mut new = world.browser();
    assert_eq!(new.sign_in_with_password("admin", PASSWORD).status, 303);
    let (device_code, user_code) = device_start_fresh(&world, false);
    assert_eq!(approve(&mut new, &user_code, None).status, 200);
    let token = device_token(&world, &device_code);
    let reply = connect_token_with(&world, &token);
    assert_eq!(reply.status, 201, "{}", reply.text());
}

#[test]
#[cfg(feature = "connect")]
fn login_fresh_signs_in_again_at_the_provider_for_a_recent_token() {
    let world = World::start_with("", |issuer, secret| {
        format!(
            "{}[extensions.connect]\nenabled = true\n",
            oidc_provider("corp", issuer, secret)
        )
    });
    world.idp.person(ada());
    let mut browser = world.browser();
    // An ordinary sign-in, which the provider says it made just now.
    assert_eq!(browser.sign_in("corp", "sub-ada").status, 303);
    assert_eq!(world.idp.asked("prompt"), None);

    // `openseat login`: the token is not recent.
    let (device_code, user_code) = device_start_fresh(&world, false);
    let reply = browser.post(
        "/auth/device",
        &[("user_code", &user_code), ("action", "approve")],
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    let token = device_token(&world, &device_code);
    let reply = connect_token_with(&world, &token);
    assert_eq!(
        (reply.status, reply.json()["code"].clone()),
        (403, serde_json::json!("auth.recent_signin_required")),
        "{}",
        reply.text()
    );

    // `openseat login --fresh`, the real CLI: Approve sends the person to
    // the provider, which is asked to sign them in again; ada has no
    // `admin` role.
    let login = CliLogin::start(
        &world.dir.path().join("cli").join("ada"),
        &world.origin(),
        &["--fresh", "--label", "fresh laptop"],
    );
    assert!(
        login
            .printed
            .contains("`--fresh` makes the page ask you to sign in again"),
        "{}",
        login.printed
    );
    let user_code = login.user_code.clone();
    let page = browser.post("/auth/device", &[("user_code", &user_code)]);
    let text = page.text();
    assert!(
        text.contains("A recent sign-in, which this request asks for, needs you to sign in again at Example Corp"),
        "{text}"
    );
    let reply = browser.post(
        "/auth/device",
        &[("user_code", &user_code), ("action", "approve")],
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    let text = reply.text();
    let (_, rest) = text.split_once("<a class=\"choice\" href=\"").unwrap();
    let address = rest.split_once('"').unwrap().0.replace("&amp;", "&");
    // An old sign-in at the provider grants nothing.
    world.idp.signed_in_seconds_ago(Some(600));
    let callback = browser.at_provider(&address, "sub-ada");
    assert_eq!(world.idp.asked("prompt").as_deref(), Some("login"));
    assert_eq!(world.idp.asked("max_age").as_deref(), Some("0"));
    refused(&browser.get(&callback), 403, "auth.forbidden");
    // One made just now does.
    world.idp.signed_in_seconds_ago(None);
    let reply = browser.post(
        "/auth/device",
        &[("user_code", &user_code), ("action", "approve")],
    );
    let text = reply.text();
    let (_, rest) = text.split_once("<a class=\"choice\" href=\"").unwrap();
    let address = rest.split_once('"').unwrap().0.replace("&amp;", "&");
    let callback = browser.at_provider(&address, "sub-ada");
    let reply = browser.get(&callback);
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert!(
        reply.text().contains("The sign-in is approved"),
        "{}",
        reply.text()
    );
    let done = login.finish();
    assert_eq!(done.code, 0, "{}", done.all());
    // The CLI's token carries the sign-in at the provider.
    let tokens = world.runtime.block_on(async {
        let ada = world.app.store.user_by_name("ada").await.unwrap().unwrap();
        world.app.store.list_tokens(Some(ada.id)).await.unwrap()
    });
    let fresh = tokens.iter().find(|t| t.label == "fresh laptop").unwrap();
    assert!(
        fresh.interactive && fresh.signed_in_at.is_some(),
        "{fresh:?}"
    );
    let ordinary = tokens.iter().find(|t| t.label == "build server").unwrap();
    assert!(
        !ordinary.interactive && ordinary.signed_in_at.is_none(),
        "{ordinary:?}"
    );
    // The browser's session is as before: still not recent.
    assert_eq!(browser.signed_in_as().as_deref(), Some("ada"));
    let form = browser.get("/auth/account/connect-tokens/new");
    assert!(
        form.text().contains("Sign in again at Example Corp"),
        "{}",
        form.text()
    );
}

/// The form of the page that makes a token, for an account that proves
/// itself at its provider: no password.
const PROVIDER_TOKEN_FORM: &[(&str, &str)] = &[
    ("label", "by provider"),
    ("expires", "30"),
    ("space", ""),
    ("read", "on"),
];

#[test]
fn an_account_whose_provider_is_not_set_for_it_is_told_to_use_the_command_line_and_is_not_sent_round()
 {
    // The default: `fresh_sign_in` is off.
    let world = World::start_with("", |issuer, secret| {
        oidc_provider("corp", issuer, secret).replace("fresh_sign_in = true\n", "")
    });
    world.idp.person(ada());
    let mut browser = world.browser();
    assert_eq!(browser.sign_in("corp", "sub-ada").status, 303);
    let before = world.idp.discovery_fetches();
    for _ in 0..3 {
        let page = browser.get("/auth/account/tokens");
        assert_eq!(page.status, 200, "{}", page.text());
        let text = page.text();
        assert!(text.contains("cannot make a token on this page"), "{text}");
        assert!(text.contains("<code>openseat login</code>"), "{text}");
        assert!(text.contains("openseat tokens create"), "{text}");
        assert!(
            !text.contains("name=\"password\"")
                && !text.contains("<form method=\"post\" action=\"/auth/account/tokens\">"),
            "{text}"
        );
        assert!(!text.contains("Sign in again at"), "{text}");
    }
    // Nothing started a sign-in at the provider.
    assert_eq!(world.idp.asked("prompt"), None);
    assert_eq!(world.idp.discovery_fetches(), before);
    // A post of the form is refused, with a reason, not redirected.
    let made = browser.post("/auth/account/tokens", PROVIDER_TOKEN_FORM);
    assert_eq!(made.status, 403, "{}", made.text());
    assert!(
        made.text().contains("openseat tokens create"),
        "{}",
        made.text()
    );
    // The button that would send the person to the provider leads back to
    // the page, not to the provider.
    let again = browser.post("/auth/account/tokens/sign-in-again", &[]);
    assert_eq!(again.status, 303, "{}", again.text());
    assert_eq!(again.header("location"), Some("/auth/account/tokens"));
    assert!(!browser.jar.has("openseat_flow"));
    // The password page says the account has no password here.
    let page = browser.get("/auth/account/password");
    assert_eq!(page.status, 200);
    assert!(
        page.text().contains("has no password on this Hub"),
        "{}",
        page.text()
    );
    assert!(!page.text().contains("name=\"current_password\""));
    // No token was made.
    let tokens = world.runtime.block_on(async {
        let ada = world.app.store.user_by_name("ada").await.unwrap().unwrap();
        world.app.store.list_tokens(Some(ada.id)).await.unwrap()
    });
    assert!(tokens.is_empty(), "{tokens:?}");
}

#[test]
fn a_provider_set_for_it_gives_the_proof_of_the_page_within_five_minutes() {
    let world = World::start();
    world.idp.person(ada());
    let mut browser = world.browser();
    assert_eq!(browser.sign_in("corp", "sub-ada").status, 303);
    // An ordinary sign-in is no proof: the page offers a sign-in again,
    // and no password.
    let page = browser.get("/auth/account/tokens");
    let text = page.text();
    assert!(text.contains("Sign in again at Example Corp"), "{text}");
    assert!(!text.contains("name=\"password\""), "{text}");
    assert!(!text.contains("name=\"label\""), "{text}");
    let made = browser.post("/auth/account/tokens", PROVIDER_TOKEN_FORM);
    assert_eq!(made.status, 403, "{}", made.text());

    // The button leads to a page with a link: no redirect from a form.
    let start = browser.post("/auth/account/tokens/sign-in-again", &[]);
    assert_eq!(start.status, 200, "{}", start.text());
    let text = start.text();
    let (_, rest) = text.split_once("<a class=\"choice\" href=\"").unwrap();
    let address = rest.split_once('"').unwrap().0.replace("&amp;", "&");
    // An old sign-in at the provider grants nothing.
    world.idp.signed_in_seconds_ago(Some(600));
    let callback = browser.at_provider(&address, "sub-ada");
    assert_eq!(world.idp.asked("prompt").as_deref(), Some("login"));
    assert_eq!(world.idp.asked("max_age").as_deref(), Some("0"));
    refused(&browser.get(&callback), 403, "auth.forbidden");
    let made = browser.post("/auth/account/tokens", PROVIDER_TOKEN_FORM);
    assert_eq!(made.status, 403, "{}", made.text());
    // One made just now does, and leads back to the page.
    world.idp.signed_in_seconds_ago(None);
    let start = browser.post("/auth/account/tokens/sign-in-again", &[]);
    let text = start.text();
    let (_, rest) = text.split_once("<a class=\"choice\" href=\"").unwrap();
    let address = rest.split_once('"').unwrap().0.replace("&amp;", "&");
    let callback = browser.at_provider(&address, "sub-ada");
    let back = browser.get(&callback);
    assert_eq!(back.status, 303, "{}", back.text());
    assert_eq!(back.header("location"), Some("/auth/account/tokens"));
    let page = browser.get("/auth/account/tokens");
    let text = page.text();
    assert!(text.contains("signed in again at Example Corp"), "{text}");
    assert!(text.contains("name=\"label\""), "{text}");
    assert!(!text.contains("name=\"password\""), "{text}");
    let made = browser.post("/auth/account/tokens", PROVIDER_TOKEN_FORM);
    assert_eq!(made.status, 201, "{}", made.text());
    assert!(made.text().contains("class=\"value\""), "{}", made.text());
    // The page with the token in it is never kept by a cache.
    assert_eq!(made.header("cache-control"), Some("no-store"));

    // Six minutes later the proof is old: the page asks again.
    world.clock.0.fetch_add(6 * 60_000, Ordering::Relaxed);
    let page = browser.get("/auth/account/tokens");
    assert!(
        page.text().contains("Sign in again at Example Corp"),
        "{}",
        page.text()
    );
    let made = browser.post("/auth/account/tokens", PROVIDER_TOKEN_FORM);
    assert_eq!(made.status, 403, "{}", made.text());
}

/// A provider entry as `oidc_provider` writes it, with another name, and
/// with the setting `fresh_sign_in` as the test says.
fn provider_named(id: &str, name: &str, fresh: bool, issuer: &str, secret: &Path) -> String {
    let entry = oidc_provider(id, issuer, secret).replace("Example Corp", name);
    if fresh {
        entry
    } else {
        entry.replace("fresh_sign_in = true\n", "")
    }
}

#[test]
fn the_admin_scope_through_a_provider_that_is_not_set_for_it_is_refused_with_the_reason() {
    let world = World::start_with("", |issuer, secret| {
        provider_named("corp", "Example Corp", false, issuer, secret)
    });
    world
        .idp
        .person(Person::new("sub-root", 1010, "root", &["data-team"]));
    let mut browser = world.browser();
    assert_eq!(browser.sign_in("corp", "sub-root").status, 303);
    world
        .admin_cli(&["admin", "users", "update", "root", "--role", "admin"])
        .ok();
    let (device_code, user_code) = world.device_start(Some(WITH_ADMIN));
    // The page offers no way on: it says so, and only Deny is there.
    let page = browser.post("/auth/device", &[("user_code", &user_code)]);
    let text = page.text();
    assert!(text.contains("cannot grant here"), "{text}");
    assert!(!text.contains("value=\"approve\""), "{text}");
    // Approving is refused, and nothing is sent to the provider.
    let reply = browser.post(
        "/auth/device",
        &[("user_code", &user_code), ("action", "approve")],
    );
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert!(
        reply.text().contains("fresh_sign_in = true") && reply.text().contains("without `--admin`"),
        "{}",
        reply.text()
    );
    assert_eq!(world.idp.asked("prompt"), None);
    world.clock.0.fetch_add(6_000, Ordering::Relaxed);
    assert_eq!(
        world.device_poll(&device_code).json()["error"],
        "authorization_pending"
    );
}

#[test]
fn every_linked_provider_is_looked_at_and_the_second_one_set_for_it_is_used() {
    let world = World::start_with("", |issuer, secret| {
        format!(
            "{}{}",
            provider_named("corp", "Example Corp", false, issuer, secret),
            provider_named("other", "Second Corp", true, issuer, secret)
                .replace("\"analysts\"", "\"other-analysts\"")
                .replace("\"traders\"", "\"other-traders\"")
        )
    });
    world
        .idp
        .person(Person::new("sub-root", 1010, "root", &["data-team"]));
    world
        .idp
        .person(Person::new("sub-root-b", 1011, "rootb", &["data-team"]));
    let mut browser = world.browser();
    // The account is made through the first provider, and the second is
    // linked to it afterwards.
    assert_eq!(browser.sign_in("corp", "sub-root").status, 303);
    world
        .admin_cli(&["admin", "users", "update", "root", "--role", "admin"])
        .ok();
    world
        .admin_cli(&[
            "admin",
            "users",
            "link",
            "root",
            "--provider",
            "other",
            "--subject",
            "sub-root-b",
        ])
        .ok();
    let (device_code, user_code) = world.device_start(Some(WITH_ADMIN));
    let page = browser.post("/auth/device", &[("user_code", &user_code)]);
    assert!(
        page.text().contains("sign in again at Second Corp"),
        "{}",
        page.text()
    );
    let reply = browser.post(
        "/auth/device",
        &[("user_code", &user_code), ("action", "approve")],
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    let text = reply.text();
    let (_, rest) = text.split_once("<a class=\"choice\" href=\"").unwrap();
    let address = rest.split_once('"').unwrap().0.replace("&amp;", "&");
    let callback = browser.at_provider(&address, "sub-root-b");
    assert_eq!(world.idp.asked("prompt").as_deref(), Some("login"));
    let reply = browser.get(&callback);
    assert_eq!(reply.status, 200, "{}", reply.text());
    world.clock.0.fetch_add(6_000, Ordering::Relaxed);
    let poll = world.device_poll(&device_code);
    assert_eq!(poll.status, 200, "{}", poll.text());
    assert!(poll.json()["scopes"].to_string().contains("admin"));
    // The browser session is the one of before.
    assert_eq!(browser.signed_in_as().as_deref(), Some("root"));
}

#[test]
fn a_forced_sign_in_that_returns_another_account_ends_the_flow_and_gives_no_proof() {
    let world = World::start();
    world
        .idp
        .person(Person::new("sub-root", 1010, "root", &["data-team"]));
    world.idp.person(ada());
    let mut browser = world.browser();
    assert_eq!(browser.sign_in("corp", "sub-root").status, 303);
    world
        .admin_cli(&["admin", "users", "update", "root", "--role", "admin"])
        .ok();
    // Ada has an account of her own at the same provider.
    let mut other = world.browser();
    assert_eq!(other.sign_in("corp", "sub-ada").status, 303);
    let (device_code, user_code) = world.device_start(Some(WITH_ADMIN));
    let reply = browser.post(
        "/auth/device",
        &[("user_code", &user_code), ("action", "approve")],
    );
    let text = reply.text();
    let (_, rest) = text.split_once("<a class=\"choice\" href=\"").unwrap();
    let address = rest.split_once('"').unwrap().0.replace("&amp;", "&");
    // The provider's session is ada's: the answer is for another account.
    let callback = browser.at_provider(&address, "sub-ada");
    let reply = browser.get(&callback);
    refused(&reply, 403, "auth.forbidden");
    // The browser stays the session of root: no session was made for
    // ada, and nothing was granted.
    assert_eq!(browser.signed_in_as().as_deref(), Some("root"));
    world.clock.0.fetch_add(6_000, Ordering::Relaxed);
    assert_eq!(
        world.device_poll(&device_code).json()["error"],
        "authorization_pending"
    );
    let page = browser.get("/auth/account/tokens");
    assert!(!page.text().contains("name=\"label\""), "{}", page.text());
}

#[test]
fn an_account_the_local_setting_gives_no_password_is_asked_for_none_and_counts_no_failures() {
    let world = World::start_with("local = \"admin_only\"", |issuer, secret| {
        provider_named("corp", "Example Corp", true, issuer, secret)
    });
    // A publisher with a password in the store, which the Hub may not use.
    world
        .admin_cli(&["admin", "users", "create", "erin", "--role", "publisher"])
        .ok();
    world
        .admin_cli(&[
            "admin",
            "users",
            "link",
            "erin",
            "--provider",
            "corp",
            "--subject",
            "sub-erin",
        ])
        .ok();
    world
        .idp
        .person(Person::new("sub-erin", 1020, "erin", &["data-team"]));
    let mut browser = world.browser();
    assert_eq!(browser.sign_in("corp", "sub-erin").status, 303);
    let hash_before = world.runtime.block_on(async {
        let erin = world.app.store.user_by_name("erin").await.unwrap().unwrap();
        erin.password_hash
    });
    assert!(hash_before.is_some());
    // The password page has no form, and a post to it changes nothing.
    let page = browser.get("/auth/account/password");
    assert_eq!(page.status, 200);
    assert!(
        page.text().contains("has no password on this Hub"),
        "{}",
        page.text()
    );
    assert!(!page.text().contains("name=\"current_password\""));
    for _ in 0..8 {
        let reply = browser.post(
            "/auth/account/password",
            &[
                ("current_password", "a wrong password"),
                ("new_password", "a new password of the test"),
                ("new_password_again", "a new password of the test"),
            ],
        );
        assert_eq!(reply.status, 400, "{}", reply.text());
        assert!(
            reply.text().contains("has no password on this Hub"),
            "{}",
            reply.text()
        );
    }
    // The tokens page asks for a sign-in at the provider and no password;
    // a password sent to it is not looked at.
    let page = browser.get("/auth/account/tokens");
    assert!(
        !page.text().contains("name=\"password\""),
        "{}",
        page.text()
    );
    for _ in 0..8 {
        let reply = browser.post(
            "/auth/account/tokens",
            &[
                ("label", "x"),
                ("expires", "30"),
                ("space", ""),
                ("read", "on"),
                ("password", "a wrong password"),
            ],
        );
        assert_eq!(reply.status, 403, "{}", reply.text());
    }
    // No failed sign-in was counted for the account, and the password in
    // the store is the one it was.
    let (attempt, hash_after) = world.runtime.block_on(async {
        let ip: std::net::IpAddr = [127, 0, 0, 1].into();
        let attempt = world.app.store.login_attempt("erin", ip).await.unwrap();
        let erin = world.app.store.user_by_name("erin").await.unwrap().unwrap();
        (attempt, erin.password_hash)
    });
    assert!(attempt.is_none(), "{attempt:?}");
    assert_eq!(hash_after, hash_before);
    assert!(
        !world
            .event_kinds()
            .iter()
            .any(|k| k == "sign_in.throttled" || k == "sign_in.failed"),
        "{:?}",
        world.event_kinds()
    );
}

/// The value of the input of the code on a page.
fn code_input_value(text: &str) -> String {
    let (_, rest) = text.split_once("name=\"user_code\"").unwrap();
    let (_, rest) = rest.split_once("value=\"").unwrap();
    rest.split_once('"').unwrap().0.to_owned()
}

#[test]
fn an_old_session_without_a_password_signs_out_and_in_and_comes_back_to_its_code() {
    let world = World::start();
    world.idp.person(ada());
    let mut browser = world.browser();
    // Signed in six minutes ago, by the Hub's clock, through the provider
    // only: no password.
    world.clock.0.fetch_add(-6 * 60_000, Ordering::Relaxed);
    assert_eq!(browser.sign_in("corp", "sub-ada").status, 303);
    world.clock.0.fetch_add(6 * 60_000, Ordering::Relaxed);
    let (device_code, user_code) = world.device_start(None);

    // A code in the address is ignored, as before.
    let foreign = browser.get("/auth/device?user_code=ABCD2345");
    assert_eq!(foreign.status, 200, "{}", foreign.text());
    assert_eq!(code_input_value(&foreign.text()), "");

    // The page for the request asks to sign out and in again, and keeps the
    // code in a cookie of its own, not in the address.
    let page = browser.post("/auth/device", &[("user_code", &user_code)]);
    let text = page.text();
    assert!(text.contains("Sign out and sign in again"), "{text}");
    assert!(!text.contains("value=\"approve\""), "{text}");
    assert!(!text.contains("user_code=ABCD"), "{text}");
    let set = page
        .headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case("set-cookie"))
        .map(|(_, v)| v.as_str())
        .find(|v| v.starts_with("openseat_device="))
        .unwrap_or_else(|| panic!("no cookie for the code: {:?}", page.headers));
    assert!(
        set.contains("HttpOnly") && set.contains("SameSite=Lax"),
        "{set}"
    );
    // Approving with the old session is refused, with the same page.
    let reply = browser.post(
        "/auth/device",
        &[("user_code", &user_code), ("action", "approve")],
    );
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert!(
        reply.text().contains("Sign out and sign in again"),
        "{}",
        reply.text()
    );
    world.clock.0.fetch_add(6_000, Ordering::Relaxed);
    assert_eq!(
        world.device_poll(&device_code).json()["error"],
        "authorization_pending"
    );

    // Sign out, which goes to the sign-in page with a way back to the
    // page for codes; sign in again; and the code is there.
    let out = browser.post("/auth/signout?return=%2Fauth%2Fdevice", &[]);
    assert_eq!(out.status, 303, "{}", out.text());
    assert_eq!(
        out.header("location"),
        Some("/auth/signin?return=%2Fauth%2Fdevice")
    );
    assert_eq!(browser.signed_in_as(), None);
    assert_eq!(browser.sign_in("corp", "sub-ada").status, 303);
    let back = browser.get("/auth/device");
    assert_eq!(back.status, 200, "{}", back.text());
    assert_eq!(code_input_value(&back.text()), user_code.replace('-', ""));
    // The code is kept for one visit only.
    let again = browser.get("/auth/device");
    assert_eq!(code_input_value(&again.text()), "");
    // The new session approves, and nothing sends the person round again.
    let page = browser.post("/auth/device", &[("user_code", &user_code)]);
    assert!(page.text().contains("value=\"approve\""), "{}", page.text());
    assert!(!page.text().contains("Sign out and sign in again"));
    let reply = browser.post(
        "/auth/device",
        &[("user_code", &user_code), ("action", "approve")],
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert!(
        reply.text().contains("The sign-in is approved"),
        "{}",
        reply.text()
    );
    world.clock.0.fetch_add(6_000, Ordering::Relaxed);
    assert_eq!(world.device_poll(&device_code).status, 200);
}

#[test]
fn when_the_five_minutes_run_out_before_approve_the_page_comes_back_with_the_code() {
    let world = World::start();
    world.idp.person(ada());
    let mut browser = world.browser();
    assert_eq!(browser.sign_in("corp", "sub-ada").status, 303);
    let (device_code, user_code) = world.device_start(None);
    let page = browser.post("/auth/device", &[("user_code", &user_code)]);
    assert!(page.text().contains("value=\"approve\""), "{}", page.text());
    // The page stays open for six minutes.
    world.clock.0.fetch_add(6 * 60_000, Ordering::Relaxed);
    let reply = browser.post(
        "/auth/device",
        &[("user_code", &user_code), ("action", "approve")],
    );
    assert_eq!(reply.status, 403, "{}", reply.text());
    let text = reply.text();
    assert!(text.contains("Sign out and sign in again"), "{text}");
    assert!(text.contains("more than five minutes"), "{text}");
    assert!(text.contains("What it asks for"), "{text}");
    assert!(!text.contains("<label for=\"user_code\">"), "{text}");
    assert_eq!(
        world.device_poll(&device_code).json()["error"],
        "authorization_pending"
    );
}
