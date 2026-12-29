//! A Hub inside the test with the accounts and the two galaxies of the plan,
//! for the tests of galaxies and of their spaces.

#![allow(dead_code)]

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use openseat_auth::dashboard::challenge_of;
use openseat_auth::galaxies::NewGalaxy;
use openseat_auth::session::CookieKind;
use openseat_hub::api::{self, Ctx, ErrorMark, reviews};
use openseat_hub::startup;
use openseat_hub::state::App;
use openseat_store::model::{Principal as Member, Session};
use openseat_store::repo::{GalaxyRepo, GroupRepo, ReviewRepo, SessionRepo, UserRepo};
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::config::HubConfig;
use openseat_types::id::{SessionId, UserId};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use tower::ServiceExt;

pub const PASSWORD: &str = "a password of the test";
pub const HERE: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
pub const MINUTE: i64 = 60_000;

pub const ANALYTICS: &str = "/api/v1/galaxies/analytics";

pub fn config(dir: &std::path::Path, extra: &str) -> HubConfig {
    let database = openseat_store::testing_postgres::database_table_for(dir);
    HubConfig::parse(&format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8443\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
         [access]\ncache_ttl = \"200ms\"\nmax_stale = \"5s\"\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [dashboard]\nenabled = true\nhost = \"dash.test\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
         [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\n\
         [safeguards]\nallow_unprotected = true\n{extra}{database}",
        dir.display(),
    ))
    .unwrap()
}

/// A Hub inside the test, and a token for each account by its name.
pub struct Hub {
    _dir: tempfile::TempDir,
    pub app: Arc<App>,
    pub router: axum::Router,
    pub tokens: BTreeMap<String, String>,
    /// How many reviews were prepared: each has a session of its own.
    reviews: AtomicI64,
}

/// A review that waits: who prepared it, how long ago the session signed in,
/// and the id.
pub struct Prepared {
    pub who: String,
    pub age: i64,
    pub id: String,
    pub answer: Value,
}

#[derive(Debug)]
pub struct Answer {
    pub status: StatusCode,
    pub code: Option<String>,
    pub body: Vec<u8>,
}

impl Answer {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|_| panic!("not JSON: {}", String::from_utf8_lossy(&self.body)))
    }

    pub fn message(&self) -> String {
        self.json()["message"].as_str().unwrap().to_owned()
    }

    /// The status and the error code.
    pub fn outcome(&self) -> (u16, Option<&str>) {
        (self.status.as_u16(), self.code.as_deref())
    }

    pub fn names(&self) -> Vec<String> {
        self.json()["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["name"].as_str().unwrap().to_owned())
            .collect()
    }
}

impl Hub {
    pub async fn start(extra: &str) -> Hub {
        Hub::start_with(extra, |_| ()).await
    }

    /// [`Hub::start`] with a configuration that `change` alters.
    pub async fn start_with(extra: &str, change: impl FnOnce(&mut HubConfig)) -> Hub {
        let dir = tempfile::Builder::new()
            .prefix("osh")
            .tempdir_in("/tmp")
            .unwrap();
        let mut config = config(dir.path(), extra);
        change(&mut config);
        let app = startup::build(config, None).await.unwrap();
        Hub::of(dir, app).await
    }

    /// [`Hub::start`] with these backends in the place of `testing` and of
    /// the entries of the kind `test` in `extra`, and with this clock.
    #[allow(dead_code)]
    pub async fn start_on(
        extra: &str,
        given: Vec<(String, Arc<dyn openseat_exec::set::KindBackend>)>,
        clock: Arc<dyn openseat_dispatch::Clock>,
    ) -> Hub {
        let dir = tempfile::Builder::new()
            .prefix("osh")
            .tempdir_in("/tmp")
            .unwrap();
        let mut config = config(dir.path(), extra);
        config.backends[0].kind = openseat_types::config::BackendKind::Test;
        let app = startup::build_with_backends(
            config,
            None,
            Arc::new(openseat_auth::SystemClock),
            openseat_hub::eval_child::Checker::new(env!("CARGO_BIN_EXE_openseat-hub")),
            clock,
            given,
        );
        Hub::of(dir, app.await.unwrap()).await
    }

    /// [`Hub::start`] with this clock of the accounts and galaxies.
    #[allow(dead_code)]
    pub async fn start_at(clock: Arc<dyn openseat_auth::Clock>) -> Hub {
        let dir = tempfile::Builder::new()
            .prefix("osh")
            .tempdir_in("/tmp")
            .unwrap();
        let app = startup::build_with_backends(
            config(dir.path(), ""),
            None,
            clock,
            openseat_hub::eval_child::Checker::new(env!("CARGO_BIN_EXE_openseat-hub")),
            Arc::new(openseat_dispatch::SystemClock::new()),
            Vec::new(),
        );
        Hub::of(dir, app.await.unwrap()).await
    }

    async fn of(dir: tempfile::TempDir, app: Arc<App>) -> Hub {
        startup::recover(&app).await.unwrap();
        let otp = app.auth.init_admin("adm", None).await.unwrap().password;
        let mut hub = Hub {
            router: api::router(Arc::clone(&app)),
            app,
            tokens: BTreeMap::new(),
            reviews: AtomicI64::new(0),
            _dir: dir,
        };
        hub.first_sign_in("adm", &otp, true).await;
        hub
    }

    /// Replaces the one-time password and keeps a token of the account.
    pub async fn first_sign_in(&mut self, name: &str, otp: &str, admin: bool) {
        let mut request = TokenRequest {
            username: name.to_owned(),
            password: otp.to_owned(),
            label: "test".to_owned(),
            admin,
            provider: None,
        };
        let auth = &self.app.auth;
        let refused = auth.exchange_password(&request, HERE).await.unwrap_err();
        let change: PasswordChangeRequired =
            serde_json::from_value(refused.detail.unwrap()).unwrap();
        auth.change_password_with_token(&change.change_token, PASSWORD, Some(HERE))
            .await
            .unwrap();
        request.password = PASSWORD.to_owned();
        let made = auth.exchange_password(&request, HERE).await.unwrap();
        self.tokens.insert(name.to_owned(), made.token);
    }

    pub async fn account(&mut self, name: &str, role: &str) -> UserId {
        let made = self
            .post("adm", "/api/v1/users", json!({"name": name, "role": role}))
            .await;
        assert_eq!(made.outcome(), (201, None), "{}", made.json());
        let otp = made.json()["one_time_password"]
            .as_str()
            .unwrap()
            .to_owned();
        // The administrators and the manager of accounts have a token that
        // covers what their server roles give.
        let wide = !matches!(role, "publisher" | "viewer");
        self.first_sign_in(name, &otp, wide).await;
        self.id_of(name).await
    }

    pub async fn id_of(&self, name: &str) -> UserId {
        let found = self.app.store.user_by_name(name).await.unwrap();
        found.expect("the account").id
    }

    pub fn token(&self, who: &str) -> &str {
        &self.tokens[who]
    }

    pub async fn send(
        &self,
        token: &str,
        method: &str,
        path: &str,
        revision: Option<i64>,
        body: Option<Value>,
    ) -> Answer {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(revision) = revision {
            request = request.header(header::IF_MATCH, revision.to_string());
        }
        let body = body.map_or_else(Body::empty, |v| Body::from(v.to_string()));
        let mut request = request.body(body).unwrap();
        request.extensions_mut().insert(Ctx {
            request_id: "test-request".to_owned(),
            client: HERE,
            https: false,
        });
        let response = self.router.clone().oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        Answer {
            status: parts.status,
            code: parts
                .extensions
                .get::<ErrorMark>()
                .map(|mark| mark.0.code.as_str().to_owned()),
            body: body.collect().await.unwrap().to_bytes().to_vec(),
        }
    }

    pub async fn get(&self, who: &str, path: &str) -> Answer {
        self.send(self.token(who), "GET", path, None, None).await
    }

    pub async fn post(&self, who: &str, path: &str, body: Value) -> Answer {
        self.send(self.token(who), "POST", path, None, Some(body))
            .await
    }

    pub async fn change(
        &self,
        who: &str,
        method: &str,
        path: &str,
        revision: i64,
        body: Option<Value>,
    ) -> Answer {
        self.send(self.token(who), method, path, Some(revision), body)
            .await
    }

    /// A galaxy with its owner, written past the routes.
    pub async fn galaxy(&self, name: &str, owner: &str) {
        let adm = self.principal("adm").await;
        let new = NewGalaxy {
            name: name.parse().unwrap(),
            title: None,
            description: None,
            owner: Some(self.id_of(owner).await),
        };
        self.app.auth.create_galaxy(&adm, new).await.unwrap();
    }

    pub async fn principal(&self, who: &str) -> openseat_auth::Principal {
        let auth = &self.app.auth;
        auth.authenticate_bearer(self.token(who), None)
            .await
            .unwrap()
    }

    pub async fn join(&self, galaxy: &str, member: Member, role: &str) {
        let adm = self.principal("adm").await;
        let found = self.app.store.galaxy_by_name(galaxy).await.unwrap();
        let id = found.expect("the galaxy").id;
        self.app
            .auth
            .put_galaxy_member(&adm, id, member, role, 0)
            .await
            .unwrap();
    }

    /// The revision of the member as the route lists it.
    pub async fn member_revision(&self, kind: &str, name: &str) -> i64 {
        let listed = self.get("adm", &format!("{ANALYTICS}/members")).await;
        listed
            .json()
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["kind"] == kind && m["name"] == name)
            .unwrap_or_else(|| panic!("no member {name}: {}", listed.json()))["revision"]
            .as_i64()
            .unwrap()
    }

    /// A token of the dashboard for a session of the account that signed in
    /// by proof `age` ago.
    pub async fn dashboard(&self, who: &str, age: i64) -> String {
        let value = format!("{:x>43}", format!("{who}-{age}"));
        let now = self.app.now();
        let session = Session {
            id: SessionId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            user_id: self.id_of(who).await,
            value_hash: openseat_secrets::token_hash(&value),
            expires_at: now + 3_600_000,
            last_seen_at: now,
            signed_in_at: Some(now - age),
            not_after: None,
        };
        self.app.store.insert_session(&session).await.unwrap();
        let secret = format!("{:0>43}", "secret");
        let auth = &self.app.auth;
        let authorized = auth
            .authorize_dashboard(Some(&value), &challenge_of(&secret))
            .await
            .unwrap();
        let openseat_auth::dashboard::DashboardAuthorized::Code(code) = authorized else {
            panic!("no code for the session");
        };
        auth.exchange_dashboard_code(&code, &secret)
            .await
            .unwrap()
            .value
    }

    /// Asks for a review with a token of the dashboard whose session signed
    /// in about `age` ago, and its age.
    pub async fn ask_review(&self, who: &str, age: i64, body: Value) -> (i64, Answer) {
        let age = age + self.reviews.fetch_add(1, Ordering::Relaxed);
        let token = self.dashboard(who, age).await;
        let mut body = body;
        body["return_to"] = json!("/");
        let answer = self.send(&token, "POST", "/api/v1/reviews", None, Some(body));
        (age, answer.await)
    }

    /// A review of the change, which the Hub prepares.
    pub async fn prepared(&self, who: &str, age: i64, body: Value) -> Prepared {
        let (age, made) = self.ask_review(who, age, body).await;
        assert_eq!(made.outcome(), (201, None), "{}", made.json());
        let answer = made.json();
        Prepared {
            who: who.to_owned(),
            age,
            id: answer["id"].as_str().unwrap().to_owned(),
            answer,
        }
    }

    /// What the page of the review says, a line for each.
    pub async fn words(&self, review: &Prepared) -> Vec<String> {
        let row = self.app.store.review(&review.id).await.unwrap().unwrap();
        reviews::words(&reviews::stored_of(&row).unwrap())
    }

    /// The page of the review as its person's browser shows it.
    pub async fn page(&self, review: &Prepared) -> String {
        let request = Request::builder().method("GET");
        let (status, page) = self.browser(review, request, Body::empty()).await;
        assert_eq!(status, 200, "{page}");
        page
    }

    /// The page of a review that was agreed to once.
    #[allow(dead_code)]
    pub async fn used_page(&self, review: &Prepared) -> String {
        let request = Request::builder().method("GET");
        let (status, page) = self.browser(review, request, Body::empty()).await;
        assert_eq!(status, 409, "{page}");
        page
    }

    /// The person agrees on the page of the Hub, with the password and the
    /// name typed: the status and the page.
    pub async fn agree(&self, review: &Prepared, name: &str) -> (u16, String) {
        self.agree_with(review, PASSWORD, name).await
    }

    pub async fn agree_with(&self, review: &Prepared, password: &str, name: &str) -> (u16, String) {
        let form = format!("password={}&confirm={name}", password.replace(' ', "+"));
        let request = Request::builder()
            .method("POST")
            .header(header::ORIGIN, self.app.hub_origin.clone())
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        self.browser(review, request, Body::from(form)).await
    }

    /// Sends a request for the review's page with its session's cookie.
    async fn browser(
        &self,
        review: &Prepared,
        request: axum::http::request::Builder,
        body: Body,
    ) -> (u16, String) {
        let value = format!("{:x>43}", format!("{}-{}", review.who, review.age));
        let cookies = self.app.auth.cookies();
        let cookie = cookies.set(CookieKind::Session, &value, false).unwrap();
        let mut request = request
            .uri(format!("/auth/review/{}", review.id))
            .header(header::COOKIE, cookie.split(';').next().unwrap())
            .body(body)
            .unwrap();
        request.extensions_mut().insert(Ctx {
            request_id: "test-request".to_owned(),
            client: HERE,
            https: false,
        });
        let answer = self.router.clone().oneshot(request).await.unwrap();
        let status = answer.status().as_u16();
        let body = answer.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// The person agrees, and the change is made.
    pub async fn agreed(&self, review: &Prepared, name: &str) {
        let (status, page) = self.agree(review, name).await;
        assert_eq!(status, 303, "{page}");
        assert_eq!(self.ended(review).await, "done", "{page}");
    }

    /// The review as the API shows it, once its changes are gone: it still
    /// says what it was of.
    pub async fn still_of(&self, review: &Prepared, kind: &str, name: &str) {
        let row = self.app.store.review(&review.id).await.unwrap().unwrap();
        assert_eq!(row.changes, "[]");
        let shown = openseat_hub::api::reviews::to_api(&row, self.app.now()).unwrap();
        let shown = serde_json::to_value(shown).unwrap();
        assert_eq!(shown["object"], json!({"kind": kind, "name": name}));
        assert!(shown.get("space").is_none(), "{shown}");
    }

    /// How the review ended: `done`, or the code of the refusal.
    pub async fn ended(&self, review: &Prepared) -> String {
        let row = self.app.store.review(&review.id).await.unwrap().unwrap();
        let outcome = row.outcome.unwrap_or_default();
        outcome.split(' ').next().unwrap_or_default().to_owned()
    }
}

/// The accounts and the two galaxies of the plan: `gown`, `gadm`, `gpub` and
/// `gmem` hold the four galaxy roles in `analytics`, `vwr` is a member there
/// through the group `team`, and `adm2` owns `finance`.
pub async fn world_with(extra: &str) -> Hub {
    world_on(Hub::start(extra).await).await
}

/// The world on this Hub.
pub async fn world_on(mut hub: Hub) -> Hub {
    let role = json!({
        "kind": "server", "name": "account-manager",
        "permissions": ["server.users.read", "server.users.manage"],
    });
    let made = hub.post("adm", "/api/v1/roles", role).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    hub.account("adm2", "admin").await;
    hub.account("mgr", "account-manager").await;
    for name in ["gown", "gadm", "gpub", "gmem", "pub-plain"] {
        hub.account(name, "publisher").await;
    }
    hub.account("vwr", "viewer").await;
    let body = json!({"name": "team", "members": ["vwr"]});
    let made = hub.post("adm", "/api/v1/groups", body).await;
    assert_eq!(made.outcome(), (201, None), "{}", made.json());
    hub.galaxy("analytics", "gown").await;
    hub.galaxy("finance", "adm2").await;
    for (name, role) in [("gadm", "admin"), ("gpub", "publisher"), ("gmem", "member")] {
        let id = hub.id_of(name).await;
        hub.join("analytics", Member::User(id), role).await;
    }
    let team = hub.app.store.group_by_name("team").await.unwrap().unwrap();
    hub.join("analytics", Member::Group(team.id), "member")
        .await;
    hub
}

pub async fn world() -> Hub {
    world_with("").await
}
