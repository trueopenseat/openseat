#![allow(dead_code)]

// A Hub inside the test process behind its real listener, over plain
// HTTP, with the helpers the tests of the front page and of the marking of
// answers share. Included with `#[path]` by a test program that has
// declared `mod common;`.

use crate::common::{Reply, http};
use openseat_auth::session::CookieKind;
use openseat_exec::set::KindBackend;
use openseat_hub::state::App;
use openseat_hub::{listener, startup};
use openseat_store::model::{self, Owner, Principal, SpaceRole};
use openseat_store::repo::{AccessRepo, SpaceRepo, UserRepo};
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::config::HubConfig;
use openseat_types::id::{SpaceId, SpaceName};
use openseat_types::project::Visibility;
use openseat_types::settings::SpaceSettings;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

pub const PASSWORD: &str = "a password of the test";
/// A time before every `updated_at` a test gives a space.
pub const T0: i64 = 1_700_000_000_000;

/// Makes the backend of a Hub from its configuration.
pub type MakeBackend<'a> = dyn Fn(&HubConfig) -> Arc<dyn KindBackend> + 'a;

pub struct PlainHub {
    pub runtime: tokio::runtime::Runtime,
    pub dir: tempfile::TempDir,
    pub port: u16,
    pub app: Arc<App>,
    /// A token of the administrator with every scope.
    pub admin: String,
    _stop: tokio::sync::watch::Sender<bool>,
}

/// The tests of a program are one process. A Hub's connections would stay
/// until it ends, and a database server has only so many.
impl Drop for PlainHub {
    fn drop(&mut self) {
        let store = &self.app.store;
        self.runtime.block_on(async {
            let _ = tokio::time::timeout(Duration::from_secs(5), store.close()).await;
        });
    }
}

/// A user of the test: the token of the API and the cookie of a page.
pub struct Person {
    pub name: String,
    pub token: String,
    /// `name=value`, as a browser sends it.
    pub cookie: String,
}

impl PlainHub {
    /// A Hub in the `subdomain` mode on the testing-only backend.
    pub fn start(extra: &str) -> PlainHub {
        Self::start_in("mode = \"subdomain\"\ndomain = \"apps.test\"\n", extra)
    }

    /// A Hub with these lines in `[content]`; `extra` is added at the end
    /// of the configuration.
    pub fn start_in(content: &str, extra: &str) -> PlainHub {
        Self::start_as(content, extra, None)
    }

    /// As [`Self::start_in`], on the backend `make` returns for the
    /// configuration: for a test that must set what no configuration can.
    pub fn start_on(content: &str, extra: &str, make: &MakeBackend<'_>) -> PlainHub {
        Self::start_as(content, extra, Some(make))
    }

    fn start_as(content: &str, extra: &str, make: Option<&MakeBackend<'_>>) -> PlainHub {
        // The kind of an entry whose backend is given to the Hub.
        let kind = if make.is_some() { "test" } else { "process" };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::Builder::new()
            .prefix("osh")
            .tempdir_in("/tmp")
            .unwrap();
        // Held from here on: a port only found free can be taken by
        // another test before the server binds it.
        let held = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        held.set_nonblocking(true).unwrap();
        let port = held.local_addr().unwrap().port();
        let loopback = Ipv4Addr::LOCALHOST;
        let text = format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"{loopback}:{port}\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\n{content}\
             [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"{kind}\"\ndefault = true\n\n\
             [safeguards]\nallow_unprotected = true\n{extra}\n{1}",
            dir.path().display(),
            openseat_store::testing_postgres::database_table_for(dir.path())
        );
        let config = HubConfig::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        listener::install_crypto_provider();
        let (app, admin) = runtime.block_on(async {
            let app = match make {
                None => startup::build(config, None).await,
                Some(make) => {
                    let given = vec![("testing".to_owned(), make(&config))];
                    startup::build_with_backends(
                        config,
                        None,
                        Arc::new(openseat_auth::SystemClock),
                        openseat_hub::eval_child::Checker::new(env!("CARGO_BIN_EXE_openseat-hub")),
                        Arc::new(openseat_dispatch::SystemClock::new()),
                        given,
                    )
                    .await
                }
            }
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
        let hub = PlainHub {
            runtime,
            dir,
            port,
            app,
            admin,
            _stop: stop,
        };
        for _ in 0..200 {
            if std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok() {
                return hub;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("the Hub does not listen");
    }

    /// Starts what a Hub starts after it is built (deployments need it).
    pub fn recover(&self) {
        self.runtime.block_on(startup::recover(&self.app)).unwrap();
    }

    pub fn host(&self) -> String {
        format!("localhost:{}", self.port)
    }

    pub fn origin(&self) -> String {
        format!("http://localhost:{}", self.port)
    }

    /// A request of the API, with a token or without.
    pub fn api(&self, method: &str, path: &str, token: Option<&str>, json: Option<&str>) -> Reply {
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

    /// A page of the Hub as a browser asks for it, with a cookie or not.
    pub fn page(&self, cookie: Option<&str>, path: &str) -> Reply {
        let mut headers: Vec<(&str, &str)> = Vec::new();
        if let Some(cookie) = cookie {
            headers.push(("Cookie", cookie));
        }
        http(self.port, "GET", &self.host(), path, &headers, None)
    }

    /// A new user with a password, a token and a signed-in browser.
    pub fn person(&self, name: &str, role: &str) -> Person {
        let made = self.api(
            "POST",
            "/api/v1/users",
            Some(&self.admin),
            Some(&format!("{{\"name\":\"{name}\",\"role\":\"{role}\"}}")),
        );
        assert_eq!(made.status, 201, "{}", made.text());
        let otp = made.json()["one_time_password"]
            .as_str()
            .unwrap()
            .to_owned();
        let token = self
            .runtime
            .block_on(token_for(&self.app, name, &otp, false));
        Person {
            name: name.to_owned(),
            token,
            cookie: self.cookie_of(name),
        }
    }

    /// The session cookie of a new sign-in of the user.
    pub fn cookie_of(&self, name: &str) -> String {
        self.sign_in_of(name).0
    }

    /// The session cookie of a new sign-in of the user, and the session.
    pub fn sign_in_of(&self, name: &str) -> (String, openseat_types::id::SessionId) {
        let client = IpAddr::V4(Ipv4Addr::LOCALHOST);
        self.runtime.block_on(async {
            let signed_in = self.app.auth.sign_in(name, PASSWORD, client).await.unwrap();
            let cookie = self
                .app
                .auth
                .cookies()
                .set(CookieKind::Session, &signed_in.value, false)
                .unwrap();
            let session = openseat_store::repo::SessionRepo::session_by_hash(
                &self.app.store,
                &openseat_secrets::token_hash(&signed_in.value),
            )
            .await
            .unwrap()
            .unwrap();
            (cookie.split(';').next().unwrap().to_owned(), session.id)
        })
    }

    /// The administrator as a person.
    pub fn admin_person(&self) -> Person {
        Person {
            name: "admin".to_owned(),
            token: self.admin.clone(),
            cookie: self.cookie_of("admin"),
        }
    }

    pub fn group(&self, name: &str, members: &[&str]) {
        let body = serde_json::json!({"name": name, "members": members}).to_string();
        let made = self.api("POST", "/api/v1/groups", Some(&self.admin), Some(&body));
        assert_eq!(made.status, 201, "{}", made.text());
    }

    /// Puts a space straight into the store, as `owner` has it.
    pub fn add_space(
        &self,
        name: &str,
        owner: &str,
        visibility: Visibility,
        title: Option<&str>,
        content_type: &str,
        updated_at: i64,
    ) -> SpaceId {
        self.runtime.block_on(async {
            let owner = self.app.store.user_by_name(owner).await.unwrap().unwrap();
            let space = model::Space {
                id: SpaceId::new(),
                created_at: T0,
                updated_at,
                revision: 1,
                name: name.parse::<SpaceName>().expect("a valid space name"),
                content_type: content_type.to_owned(),
                kind: model::SpaceKind::Service,
                title: title.map(str::to_owned),
                external: None,
                owner: Owner::User(owner.id),
                visibility,
                settings: SpaceSettings::default(),
                active_version_id: None,
                secrets_revision: 0,
                node_id: "node-1".to_owned(),
                backend: None,
            };
            self.app.store.insert_space(&space).await.unwrap();
            space.id
        })
    }

    /// Gives a user the role in a space.
    pub fn grant_user(&self, space: SpaceId, user: &str, role: SpaceRole) {
        self.runtime.block_on(async {
            let user = self.app.store.user_by_name(user).await.unwrap().unwrap();
            self.put_rule(space, Principal::User(user.id), role).await;
        });
    }

    /// Gives a group the role in a space.
    pub fn grant_group(&self, space: SpaceId, group: &str, role: SpaceRole) {
        use openseat_store::repo::GroupRepo;
        self.runtime.block_on(async {
            let group = self.app.store.group_by_name(group).await.unwrap().unwrap();
            self.put_rule(space, Principal::Group(group.id), role).await;
        });
    }

    async fn put_rule(&self, space: SpaceId, principal: Principal, role: SpaceRole) {
        let rule = model::AccessRule {
            created_at: T0,
            space_id: space,
            principal,
            role,
            galaxy_bound: false,
        };
        self.app.store.put_access_rule(&rule).await.unwrap();
    }
}

/// A password exchanged for a token, replacing the one-time password.
pub async fn token_for(app: &App, user: &str, otp: &str, admin: bool) -> String {
    let client = IpAddr::V4(Ipv4Addr::LOCALHOST);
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
