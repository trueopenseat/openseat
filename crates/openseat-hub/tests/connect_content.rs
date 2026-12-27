#![cfg(feature = "connect")]
//! Content items through the Connect extension: creating, reading,
//! listing, finding by name and updating them, the names they get, their
//! environment variables, the content check, and the inner requests they
//! become (stage 3b, piece B of 3b.1; gate G-3's lines on lookups).
//!
//! The Hub is the real one behind its real listener, built inside the test
//! process so that a test can read its event log and send inner requests
//! directly. The tests speak HTTP to it as Connect's clients and the Hub's
//! CLI do.

mod common;

use axum::body::Body;
use axum::http::{Extensions, Request};
use common::{Reply, http};
use http_body_util::BodyExt;
use openseat_ext_connect::InnerApi;
use openseat_hub::api::Ctx;
use openseat_hub::ext::{CONNECT, InnerClient};
use openseat_hub::state::App;
use openseat_hub::{api, listener, startup};
use openseat_store::model::ServerRole;
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::config::HubConfig;
use serde_json::{Value, json};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

const PASSWORD: &str = "a password of the test";

/// A guid no space has.
const RANDOM_GUID: &str = "0193a5b0-0000-7000-8000-0000000000ff";

struct World {
    runtime: tokio::runtime::Runtime,
    _dir: tempfile::TempDir,
    port: u16,
    app: Arc<App>,
    _stop: tokio::sync::watch::Sender<bool>,
    /// Tokens from a sign-in of the administrator and of three publishers.
    admin: String,
    pat: String,
    bob: String,
    cat: String,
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

impl World {
    fn start() -> World {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::Builder::new()
            .prefix("osh")
            .tempdir_in("/tmp")
            .unwrap();
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        held.set_nonblocking(true).unwrap();
        let port = held.local_addr().unwrap().port();
        let config = HubConfig::parse(&format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:{port}\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\n[safeguards]\nallow_unprotected = true\n\
             [extensions.connect]\nenabled = true\n",
            dir.path().display()
        ))
        .unwrap();
        listener::install_crypto_provider();
        let (app, admin, pat, bob, cat) = runtime.block_on(async {
            let app = startup::build(config, None).await.unwrap();
            let otp = app.auth.init_admin("admin", None).await.unwrap().password;
            let admin = token_for(&app, "admin", &otp, true).await;
            let principal = app.auth.authenticate_bearer(&admin, None).await.unwrap();
            let mut tokens = Vec::new();
            for name in ["pat", "bob", "cat"] {
                let made = app
                    .auth
                    .create_user(&principal, name, None, ServerRole::Publisher)
                    .await
                    .unwrap();
                tokens.push(token_for(&app, name, &made.password, false).await);
            }
            let cat = tokens.pop().unwrap();
            let bob = tokens.pop().unwrap();
            let pat = tokens.pop().unwrap();
            (app, admin, pat, bob, cat)
        });
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let server = startup::server(&app);
        runtime.spawn(async move {
            let tcp = tokio::net::TcpListener::from_std(held).unwrap();
            listener::serve(server, tcp, None, stopping, Duration::from_secs(1)).await;
        });
        World {
            runtime,
            _dir: dir,
            port,
            app,
            _stop: stop,
            admin,
            pat,
            bob,
            cat,
        }
    }

    fn host(&self) -> String {
        format!("localhost:{}", self.port)
    }

    fn origin(&self) -> String {
        format!("http://localhost:{}", self.port)
    }

    fn request(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Reply {
        let mut all = headers.to_vec();
        if !body.is_empty() {
            all.push(("Content-Type", "application/json"));
        }
        let body = (!body.is_empty()).then_some(body.as_bytes());
        http(self.port, method, &self.host(), path, &all, body)
    }

    /// A request of the Hub's own API, as its CLI sends it.
    fn api(&self, method: &str, path: &str, token: &str, json: &str) -> Reply {
        let bearer = format!("Bearer {token}");
        self.request(method, path, &[("Authorization", &bearer)], json)
    }

    /// A request of Connect's clients, with `Authorization: Key`.
    fn connect(&self, method: &str, path: &str, key: &str, body: &str) -> Reply {
        let header = format!("Key {key}");
        self.request(method, path, &[("Authorization", &header)], body)
    }

    /// A Connect-form token of the user of `token`, with `scopes`.
    fn key(&self, token: &str, scopes: Option<&str>) -> String {
        let body = match scopes {
            Some(scopes) => format!(r#"{{"label":"k","form":"connect","scopes":{scopes}}}"#),
            None => r#"{"label":"k","form":"connect"}"#.to_owned(),
        };
        let made = self.api("POST", "/api/v1/tokens", token, &body);
        assert_eq!(made.status, 201, "{}", made.text());
        made.json()["value"].as_str().unwrap().to_owned()
    }

    /// Creates content named `name` with `key`; the item.
    fn create(&self, key: &str, body: &str) -> Value {
        let made = self.connect("POST", "/__api__/v1/content", key, body);
        assert_eq!(made.status, 200, "{body}: {}", made.text());
        assert_eq!(
            made.header("content-type"),
            Some("application/json"),
            "{body}"
        );
        made.json()
    }

    /// The Hub's own view of the space with id `guid`, as its owner sees it.
    fn space(&self, token: &str, guid: &str) -> Value {
        let list = self.api("GET", &format!("/api/v1/spaces?id={guid}"), token, "");
        assert_eq!(list.status, 200, "{}", list.text());
        list.json()["items"][0].clone()
    }

    /// Makes `user` a `role` of the space `space`.
    fn grant(&self, owner: &str, space: &str, user: &str, role: &str) {
        let path = format!("/api/v1/spaces/{space}/access");
        let access = self.api("GET", &path, owner, "");
        assert_eq!(access.status, 200, "{}", access.text());
        let revision = access.json()["revision"].to_string();
        let body = json!({"visibility": "private", "rules": [
            {"principal_kind": "user", "principal": user, "role": role}
        ]})
        .to_string();
        let bearer = format!("Bearer {owner}");
        let reply = self.request(
            "PUT",
            &path,
            &[("Authorization", &bearer), ("If-Match", &revision)],
            &body,
        );
        assert_eq!(reply.status, 200, "{}", reply.text());
    }

    /// Waits until the secrets of `space` are `names`, at most ten seconds.
    fn wait_for_secrets(&self, space: &str, names: &[&str]) {
        let mut seen = Vec::new();
        for _ in 0..100 {
            let secrets = self.api(
                "GET",
                &format!("/api/v1/spaces/{space}/secrets"),
                &self.pat,
                "",
            );
            assert_eq!(secrets.status, 200, "{}", secrets.text());
            seen = secrets.json()["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["name"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>();
            if seen == names {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("the secrets of {space} are {seen:?}, not {names:?}");
    }

    fn all_events(&self) -> String {
        self.runtime.block_on(async {
            use openseat_store::repo::EventRepo;
            self.app.events.flush().await;
            let all = self.app.store.list_events(None, None, 1000).await.unwrap();
            serde_json::to_string(&all).unwrap()
        })
    }
}

#[track_caller]
fn not_found(reply: &Reply, what: &str) -> Value {
    assert_eq!(reply.status, 404, "{what}: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["code"], 4, "{what}: {body}");
    body
}

#[track_caller]
fn connect_refusal(reply: &Reply, status: u16, hub_code: &str) {
    assert_eq!(reply.status, status, "{}", reply.text());
    let body = reply.json();
    assert_eq!(body["code"], 1, "{body}");
    let text = body["error"].as_str().unwrap();
    assert!(text.starts_with(&format!("{hub_code}:")), "{text}");
    assert!(body["payload"].is_null());
}

/// What every client reads of a content item, with its JSON type.
#[track_caller]
fn is_item(item: &Value, w: &World) {
    let guid = item["guid"].as_str().unwrap();
    assert!(
        guid.parse::<openseat_types::id::SpaceId>().is_ok(),
        "{item}"
    );
    let id = item["id"].as_str().unwrap();
    assert!(id.parse::<i64>().unwrap() > 0, "{item}");
    assert!(item.get("title").is_some(), "{item}");
    assert!(item["name"].is_string(), "{item}");
    assert!(
        item["content_url"].as_str().unwrap().ends_with('/'),
        "{item}"
    );
    assert_eq!(
        item["dashboard_url"],
        format!("{}/auth/spaces/{guid}", w.origin())
    );
    assert_eq!(item["locked"], false);
    assert_eq!(item["access_type"], "acl");
    assert!(item["app_mode"].is_string());
    assert!(item["owner_guid"].is_string());
    assert!(item["created_time"].is_string());
    assert!(item["bundle_id"].is_null());
}

#[test]
fn content_is_created_read_listed_found_and_retitled() {
    let w = World::start();
    let key = w.key(&w.pat, None);
    // Created as Python's client does: a name, then the title.
    let item = w.create(&key, r#"{"name": "dashboard"}"#);
    is_item(&item, &w);
    assert_eq!(item["name"], "dashboard");
    assert!(item["title"].is_null());
    assert_eq!(item["app_mode"], "unknown");
    assert!(item["last_deployed_time"].is_null());
    let guid = item["guid"].as_str().unwrap().to_owned();
    // A space without a type, with the external name and number.
    let space = w.space(&w.pat, &guid);
    assert_eq!(space["name"], "dashboard");
    assert_eq!(space["type"], "");
    assert_eq!(space["external"]["name"], "dashboard");
    assert_eq!(space["external"]["id"].to_string(), item["id"]);
    let me = w.api("GET", "/api/v1/users/me", &w.pat, "").json();
    assert_eq!(item["owner_guid"], me["id"]);
    // Read by guid, the same item.
    let read = w.connect("GET", &format!("/__api__/v1/content/{guid}"), &key, "");
    assert_eq!(read.status, 200, "{}", read.text());
    assert_eq!(read.json(), item);
    // Found by name, exactly; Python's probe of the next name finds none.
    let found = w.connect("GET", "/__api__/v1/content?name=dashboard", &key, "");
    assert_eq!(found.status, 200);
    assert_eq!(found.json(), json!([item.clone()]));
    for other in ["dashboard1", "Dashboard", "dash"] {
        let none = w.connect(
            "GET",
            &format!("/__api__/v1/content?name={other}"),
            &key,
            "",
        );
        assert_eq!(none.json(), json!([]), "{other}");
    }
    // The title, and only the title, is applied; the name never changes.
    let patched = w.connect(
        "PATCH",
        &format!("/__api__/v1/content/{guid}"),
        &key,
        r#"{"name": "", "title": "My Dash", "description": "ignored", "min_processes": 3}"#,
    );
    assert_eq!(patched.status, 200, "{}", patched.text());
    let patched = patched.json();
    assert_eq!(patched["title"], "My Dash");
    assert_eq!(patched["name"], "dashboard");
    assert_eq!(patched["description"], "");
    let space = w.space(&w.pat, &guid);
    assert_eq!(space["name"], "dashboard");
    assert_eq!(space["title"], "My Dash");
    let revision = space["revision"].clone();
    // The same title again changes nothing.
    let again = w.connect(
        "PATCH",
        &format!("/__api__/v1/content/{guid}"),
        &key,
        r#"{"title": "My Dash"}"#,
    );
    assert_eq!(again.status, 200);
    assert_eq!(w.space(&w.pat, &guid)["revision"], revision);
    // A body that is not an object is refused, saying nothing of the space.
    connect_refusal(
        &w.connect("PATCH", &format!("/__api__/v1/content/{guid}"), &key, "[1]"),
        400,
        "request.invalid",
    );
    // R's create with a title, and the list of all the caller's content.
    let titled = w.create(&key, r#"{"name": "Sales Dashboard", "title": "Sales"}"#);
    assert_eq!(titled["title"], "Sales");
    assert_eq!(titled["name"], "Sales Dashboard");
    let titled_guid = titled["guid"].as_str().unwrap();
    assert_eq!(w.space(&w.pat, titled_guid)["name"], "sales-dashboard");
    let all = w.connect("GET", "/__api__/v1/content", &key, "").json();
    let names: Vec<_> = all
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
    // A second item of the same name for the same owner is `409`.
    connect_refusal(
        &w.connect(
            "POST",
            "/__api__/v1/content",
            &key,
            r#"{"name": "dashboard"}"#,
        ),
        409,
        "space.external_name_taken",
    );
    // A space made with the Hub's tools is not content.
    let hub_made = w.api(
        "POST",
        "/api/v1/spaces",
        &w.pat,
        r#"{"name": "hub-made", "type": "fastapi"}"#,
    );
    assert_eq!(hub_made.status, 201, "{}", hub_made.text());
    let hub_guid = hub_made.json()["id"].as_str().unwrap().to_owned();
    not_found(
        &w.connect("GET", &format!("/__api__/v1/content/{hub_guid}"), &key, ""),
        "hub-made",
    );
    let all = w.connect("GET", "/__api__/v1/content", &key, "").json();
    assert_eq!(all.as_array().unwrap().len(), 2);
    // Deleting is not served (§2): `501`, and the space stays.
    let deleted = w.connect("DELETE", &format!("/__api__/v1/content/{guid}"), &key, "");
    assert_eq!(deleted.status, 501, "{}", deleted.text());
    assert_eq!(w.space(&w.pat, &guid)["name"], "dashboard");
    // Bodies that are not what a client sends.
    for body in [
        r#"{"name": 5}"#,
        r#"{"name": "a\u0007b"}"#,
        r#"{"title": 5}"#,
    ] {
        connect_refusal(
            &w.connect("POST", "/__api__/v1/content", &key, body),
            400,
            "request.invalid",
        );
    }
    let long = format!(r#"{{"name": "{}"}}"#, "a".repeat(201));
    connect_refusal(
        &w.connect("POST", "/__api__/v1/content", &key, &long),
        400,
        "request.invalid",
    );
}

#[test]
fn names_never_clash_into_a_refusal_and_empty_names_are_random() {
    let w = World::start();
    let (pat, bob, cat) = (
        w.key(&w.pat, None),
        w.key(&w.bob, None),
        w.key(&w.cat, None),
    );
    // Two users publish `dashboard`: `dashboard` and `dashboard-2`.
    let a = w.create(&pat, r#"{"name": "dashboard"}"#);
    let b = w.create(&bob, r#"{"name": "dashboard"}"#);
    assert_eq!(
        w.space(&w.pat, a["guid"].as_str().unwrap())["name"],
        "dashboard"
    );
    assert_eq!(
        w.space(&w.bob, b["guid"].as_str().unwrap())["name"],
        "dashboard-2"
    );
    // Each finds only its own.
    let mine = w.connect("GET", "/__api__/v1/content?name=dashboard", &bob, "");
    assert_eq!(mine.json(), json!([b.clone()]));
    // With `dashboard` to `dashboard-9` taken, a random suffix.
    for n in 3..=9 {
        let made = w.api(
            "POST",
            "/api/v1/spaces",
            &w.admin,
            &format!(r#"{{"name": "dashboard-{n}"}}"#),
        );
        assert_eq!(made.status, 201, "{}", made.text());
    }
    let c = w.create(&cat, r#"{"name": "dashboard"}"#);
    let name = w.space(&w.cat, c["guid"].as_str().unwrap())["name"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(name.starts_with("dashboard-") && name.len() == 16, "{name}");
    assert_eq!(c["name"], "dashboard");
    // Publisher's first deployments (`name: ""`) by two users: two
    // random names, neither `content`.
    let p = w.create(&pat, r#"{"name": ""}"#);
    let q = w.create(&bob, r#"{"name": ""}"#);
    let p_name = w.space(&w.pat, p["guid"].as_str().unwrap())["name"].clone();
    let q_name = w.space(&w.bob, q["guid"].as_str().unwrap())["name"].clone();
    for name in [&p_name, &q_name] {
        let name = name.as_str().unwrap();
        assert!(name.starts_with("content-") && name.len() == 14, "{name}");
    }
    assert_ne!(p_name, q_name);
    assert_eq!(p["name"], "");
    // A second empty name of the same owner is no clash.
    w.create(&pat, r#"{"name": ""}"#);
    // A reserved or unusable name becomes a random one too.
    let r = w.create(&pat, r#"{"name": "admin"}"#);
    let r_name = w.space(&w.pat, r["guid"].as_str().unwrap())["name"].clone();
    assert!(r_name.as_str().unwrap().starts_with("content-"), "{r_name}");
    assert_eq!(r["name"], "admin");
}

#[test]
fn nobody_learns_of_content_they_may_not_deploy() {
    let w = World::start();
    let (pat, bob) = (w.key(&w.pat, None), w.key(&w.bob, None));
    let item = w.create(&pat, r#"{"name": "private-app"}"#);
    let guid = item["guid"].as_str().unwrap().to_owned();
    let shared = w.create(&pat, r#"{"name": "shared-app"}"#);
    let shared_guid = shared["guid"].as_str().unwrap().to_owned();
    let hub_made = w.api(
        "POST",
        "/api/v1/spaces",
        &w.bob,
        r#"{"name": "bobs-own", "type": "fastapi"}"#,
    );
    let hub_guid = hub_made.json()["id"].as_str().unwrap().to_owned();
    // Bob is a viewer of `private-app`: still not found.
    w.grant(&w.pat, "private-app", "bob", "viewer");
    let mut bodies = Vec::new();
    for g in [
        guid.as_str(),
        hub_guid.as_str(),
        RANDOM_GUID,
        "not-a-guid",
        "0193A5B0-0000-7000-8000-0000000000FF",
    ] {
        for (method, path, body) in [
            ("GET", format!("/__api__/v1/content/{g}"), ""),
            (
                "PATCH",
                format!("/__api__/v1/content/{g}"),
                r#"{"title":"x"}"#,
            ),
            ("GET", format!("/__api__/v1/content/{g}/environment"), ""),
            (
                "PATCH",
                format!("/__api__/v1/content/{g}/environment"),
                r#"[{"name":"A","value":"b"}]"#,
            ),
            ("GET", format!("/content/{g}/"), ""),
        ] {
            let reply = w.connect(method, &path, &bob, body);
            bodies.push(not_found(&reply, &format!("{method} {path}")));
        }
    }
    assert!(bodies.windows(2).all(|p| p[0] == p[1]), "{bodies:?}");
    // Nothing changed for the viewer's tries.
    assert!(w.space(&w.pat, &guid)["title"].is_null());
    // Bob's lookups list his own content only.
    assert_eq!(
        w.connect("GET", "/__api__/v1/content?name=private-app", &bob, "")
            .json(),
        json!([])
    );
    let pat_number = w.api("GET", "/api/v1/users/me", &w.pat, "").json()["number"].clone();
    let listing = w.connect(
        "GET",
        &format!("/__api__/applications?filter=account_id:{pat_number}&count=100&start=0&cont="),
        &bob,
        "",
    );
    assert_eq!(listing.status, 200, "{}", listing.text());
    assert_eq!(listing.json()["applications"], json!([]));
    assert_eq!(listing.json()["total"], 0);
    let pat_id = item["id"].as_str().unwrap();
    not_found(
        &w.connect("GET", &format!("/__api__/applications/{pat_id}"), &bob, ""),
        "applications/id",
    );
    // A collaborator reads, retitles and sets variables.
    w.grant(&w.pat, "shared-app", "bob", "collaborator");
    let read = w.connect(
        "GET",
        &format!("/__api__/v1/content/{shared_guid}"),
        &bob,
        "",
    );
    assert_eq!(read.status, 200, "{}", read.text());
    let retitled = w.connect(
        "PATCH",
        &format!("/__api__/v1/content/{shared_guid}"),
        &bob,
        r#"{"title": "Shared"}"#,
    );
    assert_eq!(retitled.status, 200, "{}", retitled.text());
    assert_eq!(retitled.json()["title"], "Shared");
    // Without a key, or with a wrong one: `401`.
    let none = w.request("GET", &format!("/__api__/v1/content/{guid}"), &[], "");
    assert_eq!(none.status, 401);
    assert_eq!(none.json()["code"], 30);
    let wrong = w.connect(
        "GET",
        "/__api__/v1/content",
        "aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09",
        "",
    );
    assert_eq!(wrong.status, 401);
    assert_eq!(wrong.json(), none.json());
}

/// A bundle as R uploads it: a gzip-compressed archive of one page.
fn a_page() -> Vec<u8> {
    use flate2::{Compression, write::GzEncoder};
    let manifest = br#"{"version":1,"metadata":{"appmode":"static","primary_html":"index.html"},"files":{"index.html":{"checksum":""}}}"#;
    let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (name, bytes) in [
        ("manifest.json", &manifest[..]),
        ("index.html", b"<p>Page</p>"),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        archive.append_data(&mut header, name, bytes).unwrap();
    }
    archive.into_inner().unwrap().finish().unwrap()
}

/// DL-4: the space of a content item has an owner that this release cannot
/// read. Connect's routes that change it answer what the Hub's own routes
/// answer, `503 node.space_elsewhere`, and change nothing. It is still read,
/// and who may not see it still learns nothing. Once a galaxy owns it, who
/// has a rule on it changes it like any other content.
#[test]
fn content_of_an_unknown_owner_is_read_and_every_change_of_it_is_refused() {
    use openseat_store::repo::SpaceRepo;
    use openseat_store::testing_galaxies as newer;
    let w = World::start();
    let (pat, bob, cat) = (
        w.key(&w.pat, None),
        w.key(&w.bob, None),
        w.key(&w.cat, None),
    );
    let item = w.create(&pat, r#"{"name": "ingest"}"#);
    let guid = item["guid"].as_str().unwrap().to_owned();
    w.grant(&w.pat, "ingest", "bob", "collaborator");
    let content = format!("/__api__/v1/content/{guid}");
    let page = a_page();
    let upload = |key: &str| {
        let header = format!("Key {key}");
        let headers = [
            ("Authorization", header.as_str()),
            ("Content-Type", "application/x-gzip"),
        ];
        let path = format!("{content}/bundles");
        http(w.port, "POST", &w.host(), &path, &headers, Some(&page))
    };
    let made = upload(&bob);
    assert_eq!(made.status, 200, "{}", made.text());
    let deploy = json!({"bundle_id": made.json()["id"]}).to_string();
    let changes = |key: &str| {
        let environment = format!("{content}/environment");
        vec![
            w.connect("PATCH", &content, key, r#"{"title": "Theirs"}"#),
            w.connect("PATCH", &environment, key, r#"[{"name":"A","value":"b"}]"#),
            upload(key),
            w.connect("POST", &format!("{content}/deploy"), key, &deploy),
        ]
    };
    let id = guid.parse().unwrap();
    let galaxy = openseat_types::id::GalaxyId::new();
    let store = &w.app.store;
    let before = w.runtime.block_on(async {
        newer::add_newer_schema(store).await.unwrap();
        newer::write_owners(store, id, None, None).await.unwrap();
        w.app.auth.cache().invalidate_all();
        store.space(id).await.unwrap().unwrap()
    });

    for reply in changes(&bob) {
        connect_refusal(&reply, 503, "node.space_elsewhere");
    }
    let read = w.connect("GET", &content, &bob, "");
    assert_eq!(read.status, 200, "{}", read.text());
    assert_eq!(read.json()["guid"], guid);
    // Who has no rule on it is told what is told of content that is not
    // there: also its owner of before.
    let nowhere = w.connect(
        "GET",
        &format!("/__api__/v1/content/{RANDOM_GUID}"),
        &cat,
        "",
    );
    let nowhere = not_found(&nowhere, "no content");
    for key in [&cat, &pat] {
        let read = w.connect("GET", &content, key, "");
        for reply in changes(key).iter().chain([&read]) {
            assert_eq!(not_found(reply, "a stranger"), nowhere);
        }
    }
    let after = w
        .runtime
        .block_on(async { store.space(id).await.unwrap().unwrap() });
    assert_eq!(after, before);

    w.runtime.block_on(async {
        newer::insert_galaxy(store, galaxy, "analytics")
            .await
            .unwrap();
        newer::give_to_galaxy(store, id, galaxy).await.unwrap();
        w.app.auth.cache().invalidate_all();
    });
    // The deployment of the bundle of before comes after another upload,
    // which replaced it: the new one is deployed.
    for reply in &changes(&bob)[..3] {
        assert!(reply.status < 300, "{} {}", reply.status, reply.text());
    }
    let deploy = json!({"bundle_id": upload(&bob).json()["id"]}).to_string();
    let reply = w.connect("POST", &format!("{content}/deploy"), &bob, &deploy);
    assert!(reply.status < 300, "{}", reply.text());
}

#[test]
fn a_key_for_one_space_acts_on_that_space_only() {
    let w = World::start();
    let full = w.key(&w.pat, None);
    let other = w.create(&full, r#"{"name": "other-app"}"#);
    let other_guid = other["guid"].as_str().unwrap().to_owned();
    let scoped = w.key(&w.pat, Some(r#"["read","deploy:scoped"]"#));
    // It creates content whose space name is exactly its space.
    let item = w.create(&scoped, r#"{"name": "scoped"}"#);
    let guid = item["guid"].as_str().unwrap().to_owned();
    assert_eq!(w.space(&w.pat, &guid)["name"], "scoped");
    // Any other name is `403` carrying `auth.forbidden`.
    for body in [r#"{"name": "another"}"#, r#"{"name": ""}"#] {
        connect_refusal(
            &w.connect("POST", "/__api__/v1/content", &scoped, body),
            403,
            "auth.forbidden",
        );
    }
    // On its own space it acts; on another of its user's, it may only look.
    let titled = w.connect(
        "PATCH",
        &format!("/__api__/v1/content/{guid}"),
        &scoped,
        r#"{"title": "Scoped"}"#,
    );
    assert_eq!(titled.status, 200, "{}", titled.text());
    let env = w.connect(
        "PATCH",
        &format!("/__api__/v1/content/{guid}/environment"),
        &scoped,
        r#"[{"name": "A", "value": "1"}]"#,
    );
    assert_eq!(env.status, 200, "{}", env.text());
    connect_refusal(
        &w.connect(
            "PATCH",
            &format!("/__api__/v1/content/{other_guid}"),
            &scoped,
            r#"{"title": "No"}"#,
        ),
        403,
        "auth.forbidden",
    );
    connect_refusal(
        &w.connect(
            "PATCH",
            &format!("/__api__/v1/content/{other_guid}/environment"),
            &scoped,
            r#"[{"name": "A", "value": "1"}]"#,
        ),
        403,
        "auth.forbidden",
    );
    assert!(w.space(&w.pat, &other_guid)["title"].is_null());
    // Its lookups list the user's extension-made spaces.
    let all = w.connect("GET", "/__api__/v1/content", &scoped, "").json();
    assert_eq!(all.as_array().unwrap().len(), 2, "{all}");
    // An `ost_` token with `read` alone creates nothing.
    let read_only = w.api(
        "POST",
        "/api/v1/tokens",
        &w.pat,
        r#"{"label":"r","scopes":["read"]}"#,
    );
    let read_only = read_only.json()["value"].as_str().unwrap().to_owned();
    connect_refusal(
        &w.connect(
            "POST",
            "/__api__/v1/content",
            &read_only,
            r#"{"name": "x"}"#,
        ),
        403,
        "auth.forbidden",
    );
    // An `ost_` token in `Authorization: Key` works as Connect's clients
    // send it.
    let as_key = w.connect("GET", "/__api__/v1/content", &w.pat, "");
    assert_eq!(as_key.status, 200, "{}", as_key.text());
}

/// A key that is none gets `401` also where the answer is known without
/// asking the Hub, and a variable without a `value` is refused.
#[test]
fn a_key_that_is_none_is_refused_before_any_shortcut() {
    let w = World::start();
    let none = "A".repeat(32);
    for path in [
        "/__api__/v1/content?name=%01",
        "/__api__/applications?filter=name:%01",
    ] {
        let reply = w.connect("GET", path, &none, "");
        assert_eq!(reply.status, 401, "{path}: {}", reply.text());
    }
    let key = w.key(&w.pat, None);
    for path in [
        "/__api__/v1/content?name=%01",
        "/__api__/applications?filter=name:%01",
    ] {
        let reply = w.connect("GET", path, &key, "");
        assert_eq!(reply.status, 200, "{path}: {}", reply.text());
    }
    let item = w.create(&key, r#"{"name": "no-value"}"#);
    let guid = item["guid"].as_str().unwrap();
    let reply = w.connect(
        "PATCH",
        &format!("/__api__/v1/content/{guid}/environment"),
        &key,
        r#"[{"name": "X"}]"#,
    );
    assert_eq!(reply.status, 400, "{}", reply.text());
}

#[test]
fn variables_become_secrets_and_their_values_never_come_back() {
    let w = World::start();
    let key = w.key(&w.pat, None);
    let item = w.create(&key, r#"{"name": "env-app"}"#);
    let guid = item["guid"].as_str().unwrap().to_owned();
    let path = format!("/__api__/v1/content/{guid}/environment");
    let value = "hello-a-value-of-the-test";
    let other_value = "another-value-of-the-test";
    let set = w.connect(
        "PATCH",
        &path,
        &key,
        &format!(
            r#"[{{"name": "MY_SETTING", "value": "{value}"}}, {{"name": "OTHER", "value": "{other_value}"}}]"#
        ),
    );
    assert_eq!(set.status, 200, "{}", set.text());
    assert_eq!(set.json(), json!(["MY_SETTING", "OTHER"]));
    // They are the space's secrets, before any upload, once the change the
    // Hub made of them is done.
    w.wait_for_secrets("env-app", &["MY_SETTING", "OTHER"]);
    let read = w.connect("GET", &path, &key, "");
    assert_eq!(read.status, 200);
    assert_eq!(read.json(), json!(["MY_SETTING", "OTHER"]));
    // `null` removes one; a reserved name refuses the whole request.
    let removed = w.connect(
        "PATCH",
        &path,
        &key,
        r#"[{"name": "OTHER", "value": null}]"#,
    );
    assert_eq!(removed.json(), json!(["MY_SETTING"]));
    w.wait_for_secrets("env-app", &["MY_SETTING"]);
    let reserved = w.connect(
        "PATCH",
        &path,
        &key,
        &format!(
            r#"[{{"name": "LATER", "value": "x"}}, {{"name": "CONNECT_X", "value": "{value}"}}]"#
        ),
    );
    connect_refusal(&reserved, 400, "settings.reserved_name");
    assert!(!reserved.text().contains(value));
    assert_eq!(
        w.connect("GET", &path, &key, "").json(),
        json!(["MY_SETTING"])
    );
    // An empty list changes nothing.
    let empty = w.connect("PATCH", &path, &key, "[]");
    assert_eq!(empty.json(), json!(["MY_SETTING"]));
    // No answer, record or log line holds a value.
    let events = w.all_events();
    assert!(!events.contains(value) && !events.contains(other_value));
    let changes = w.api("GET", "/api/v1/spaces/env-app/secrets", &w.pat, "");
    assert!(!changes.text().contains(value));
}

#[test]
fn r_s_application_lookups_answer_as_it_pages() {
    let w = World::start();
    let key = w.key(&w.pat, None);
    let number = w.api("GET", "/api/v1/users/me", &w.pat, "").json()["number"].clone();
    for name in ["rshiny", "plumber", "rmd"] {
        w.create(&key, &format!(r#"{{"name": "{name}"}}"#));
    }
    let found = w.connect(
        "GET",
        &format!(
            "/__api__/applications?filter=account_id:{number}&filter=name:rshiny&count=100&start=0&cont="
        ),
        &key,
        "",
    );
    assert_eq!(found.status, 200, "{}", found.text());
    let found = found.json();
    assert_eq!(
        (found["count"].clone(), found["total"].clone()),
        (json!(1), json!(1))
    );
    let app = &found["applications"][0];
    assert!(app["id"].is_i64(), "{app}");
    assert_eq!(app["name"], "rshiny");
    assert_eq!(app["owner_username"], "pat");
    assert!(app["guid"].is_string());
    // Paging: `start += count` until `total`.
    let mut seen = Vec::new();
    let mut start = 0;
    loop {
        let page = w
            .connect(
                "GET",
                &format!("/__api__/applications?filter=account_id:{number}&count=2&start={start}"),
                &key,
                "",
            )
            .json();
        assert_eq!(page["total"], 3);
        let items = page["applications"].as_array().unwrap();
        seen.extend(items.iter().map(|a| a["name"].as_str().unwrap().to_owned()));
        start += page["count"].as_u64().unwrap();
        if start >= 3 {
            break;
        }
    }
    seen.sort();
    assert_eq!(seen, ["plumber", "rmd", "rshiny"]);
    // `applications/{id}` for a record without a guid.
    let one = w.connect(
        "GET",
        &format!("/__api__/applications/{}", app["id"]),
        &key,
        "",
    );
    assert_eq!(one.status, 200, "{}", one.text());
    assert_eq!(one.json()["guid"], app["guid"]);
    not_found(
        &w.connect("GET", "/__api__/applications/999999", &key, ""),
        "id",
    );
    not_found(&w.connect("GET", "/__api__/applications/x", &key, ""), "x");
    // An unknown filter is `400`.
    connect_refusal(
        &w.connect("GET", "/__api__/applications?filter=search:x", &key, ""),
        400,
        "request.invalid",
    );
    // Content made with the Hub's tools is not listed.
    w.api(
        "POST",
        "/api/v1/spaces",
        &w.pat,
        r#"{"name": "hub-made", "type": "fastapi"}"#,
    );
    let all = w.connect("GET", "/__api__/applications", &key, "").json();
    assert_eq!(all["total"], 3);
}

#[test]
fn the_content_check_never_forwards_and_without_a_key_only_redirects() {
    let w = World::start();
    let (pat, bob) = (w.key(&w.pat, None), w.key(&w.bob, None));
    let item = w.create(&pat, r#"{"name": "checked"}"#);
    let guid = item["guid"].as_str().unwrap().to_owned();
    let others = w.create(&bob, r#"{"name": "bobs"}"#);
    let others_guid = others["guid"].as_str().unwrap().to_owned();
    // Without a key: the same redirect for an existing space, another
    // user's and a random guid, with no lookup to tell them apart.
    let mut redirects = Vec::new();
    for g in [guid.as_str(), others_guid.as_str(), RANDOM_GUID] {
        for below in ["", "_bundle2/", "a/b?x=1"] {
            let reply = w.request("GET", &format!("/content/{g}/{below}"), &[], "");
            assert_eq!(reply.status, 302, "{}", reply.text());
            let location = reply.header("location").unwrap().to_owned();
            assert_eq!(location, format!("/auth/spaces/{g}"));
            redirects.push((reply.status, reply.text().replace(g, "G")));
        }
    }
    assert!(redirects.windows(2).all(|p| p[0] == p[1]));
    // A malformed guid is the not-found form, with a key and without.
    not_found(
        &w.request("GET", "/content/nonsense/", &[], ""),
        "malformed",
    );
    not_found(
        &w.connect("GET", "/content/nonsense/", &pat, ""),
        "malformed",
    );
    // With a key: nothing deployed yet is the not-found form, never a
    // redirect; another user's content is the same.
    for g in [guid.as_str(), others_guid.as_str(), RANDOM_GUID] {
        let reply = w.connect("GET", &format!("/content/{g}/"), &pat, "");
        not_found(&reply, g);
        assert!(reply.header("location").is_none());
    }
    // A wrong key is `401`.
    let wrong = w.connect(
        "GET",
        &format!("/content/{guid}/"),
        "aZ09aZ09aZ09aZ09aZ09aZ09aZ09aZ09",
        "",
    );
    assert_eq!(wrong.status, 401);
}

/// Sends a request on the Hub's own API through the extension's client.
async fn inner(api: &InnerClient, method: &str, path: &str, token: &str) -> (u16, Value) {
    let mut outer = Extensions::new();
    outer.insert(Ctx {
        request_id: "outer-request".to_owned(),
        client: [203, 0, 113, 9].into(),
        https: true,
    });
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let response = api.call(&outer, request).await;
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

#[test]
fn the_inner_requests_of_content_are_admitted_only_in_the_extension_s_form() {
    let w = World::start();
    let key = w.key(&w.pat, None);
    w.create(&key, r#"{"name": "inner-app"}"#);
    let client = InnerClient::new(api::router(Arc::clone(&w.app)), CONNECT);
    w.runtime.block_on(async {
        for (method, path) in [
            (
                "GET",
                "/api/v1/spaces?owner=me&external=true&external_name=inner-app",
            ),
            ("GET", "/api/v1/spaces/inner-app/secrets?limit=200"),
        ] {
            let (status, body) = inner(&client, method, path, &w.pat).await;
            assert_eq!(status, 200, "{method} {path}: {body}");
        }
        for (method, path) in [
            ("GET", "/api/v1/spaces/inner-app"),
            ("DELETE", "/api/v1/spaces/inner-app"),
            ("PUT", "/api/v1/spaces/inner-app/secrets/NAME"),
            ("DELETE", "/api/v1/spaces/inner-app/secrets/NAME"),
            ("GET", "/api/v1/spaces?type=fastapi"),
            ("GET", "/api/v1/spaces?owner=me&owner=bob"),
            ("GET", "/api/v1/spaces/inner-app/secrets?force=true"),
            ("GET", "/api/v1/spaces/inner-app%2Fx/secrets"),
            ("GET", "/api/v1/spaces/%2e%2e/secrets"),
            ("GET", "/api/v1/users/me?x=1"),
        ] {
            let (status, body) = inner(&client, method, path, &w.pat).await;
            assert_eq!(status, 403, "{method} {path}: {body}");
            assert_eq!(body["code"], "auth.forbidden", "{method} {path}");
        }
    });
}

/// The content requests of Connect's clients, as recorded against a
/// stand-in of Posit Connect (rsconnect-python 1.34.1, R's rsconnect
/// 1.12.0): journey, method, path, body, and the status Connect gave.
/// `GUID` stands for the guid of the journey's content, `ID` for its
/// number, `N` for the caller's number.
const RECORDED: &[(&str, &str, &str, &str, u16)] = &[
    // py-fastapi-oldserver: a first deployment, after `fastapi` exists.
    (
        "py-first",
        "GET",
        "/__api__/v1/content?name=fastapi",
        "",
        200,
    ),
    (
        "py-first",
        "GET",
        "/__api__/v1/content?name=fastapi1",
        "",
        200,
    ),
    (
        "py-first",
        "POST",
        "/__api__/v1/content",
        r#"{"name": "fastapi1"}"#,
        200,
    ),
    (
        "py-first",
        "PATCH",
        "/__api__/v1/content/GUID",
        r#"{"title": "fastapi"}"#,
        200,
    ),
    // py-envvar: a redeployment with `-E` and a new title.
    ("py-envvar", "GET", "/__api__/v1/content/GUID", "", 200),
    (
        "py-envvar",
        "PATCH",
        "/__api__/v1/content/GUID/environment",
        r#"[{"name": "MY_SETTING", "value": "hello"}]"#,
        200,
    ),
    (
        "py-envvar",
        "PATCH",
        "/__api__/v1/content/GUID",
        r#"{"title": "My API"}"#,
        200,
    ),
    // r-envvar: a first deployment with `appTitle` and `envVars`.
    (
        "r-envvar",
        "GET",
        "/__api__/applications?filter=account_id:N&filter=name:plumber-env&count=100&start=0&cont=",
        "",
        200,
    ),
    (
        "r-envvar",
        "POST",
        "/__api__/v1/content",
        r#"{"name": "plumber-env", "title": "My Plumber"}"#,
        200,
    ),
    (
        "r-envvar",
        "PATCH",
        "/__api__/v1/content/GUID/environment",
        r#"[{"name": "MY_SETTING", "value": "hello"}]"#,
        200,
    ),
    // r-shiny-norecord: the name found, then the item by guid.
    (
        "r-first",
        "POST",
        "/__api__/v1/content",
        r#"{"name": "rshiny"}"#,
        200,
    ),
    (
        "r-norecord",
        "GET",
        "/__api__/applications?filter=account_id:N&filter=name:rshiny&count=100&start=0&cont=",
        "",
        200,
    ),
    ("r-norecord", "GET", "/__api__/v1/content/GUID", "", 200),
    // r-ablate-app-guid: a listing item without a guid.
    ("r-noguid", "GET", "/__api__/applications/ID", "", 200),
];

#[test]
fn the_recorded_content_requests_of_connect_s_clients_get_connect_s_statuses() {
    let w = World::start();
    let key = w.key(&w.pat, None);
    let number = w.api("GET", "/api/v1/users/me", &w.pat, "").json()["number"].to_string();
    // What the recordings found before they began.
    let fastapi = w.create(&key, r#"{"name": "fastapi"}"#);
    let mut current = fastapi.clone();
    for (journey, method, path, body, status) in RECORDED {
        let guid = current["guid"].as_str().unwrap_or_default().to_owned();
        let id = current["id"].as_str().unwrap_or_default().to_owned();
        let path = path
            .replace("GUID", &guid)
            .replace("ID", &id)
            .replace("account_id:N", &format!("account_id:{number}"));
        let reply = w.connect(method, &path, &key, body);
        assert_eq!(
            reply.status,
            *status,
            "{journey} {method} {path}: {}",
            reply.text()
        );
        assert_eq!(reply.header("content-type"), Some("application/json"));
        let answer = reply.json();
        // What the clients read of each answer.
        if path.contains("/environment") {
            assert!(answer.as_array().unwrap().iter().all(Value::is_string));
            assert!(!reply.text().contains("hello"));
        } else if path.starts_with("/__api__/v1/content?name=") {
            assert!(answer.is_array());
        } else if path.starts_with("/__api__/applications?") {
            assert!(answer["applications"].is_array());
            assert!(answer["count"].is_u64() && answer["total"].is_u64());
            for app in answer["applications"].as_array().unwrap() {
                assert!(app["id"].is_i64() && app["name"].is_string(), "{app}");
            }
        } else if path.starts_with("/__api__/applications/") {
            assert!(answer["id"].is_i64() && answer["guid"].is_string());
        } else {
            is_item(&answer, &w);
            if *method == "POST" {
                current = answer;
            }
        }
    }
    // The probe found `fastapi` and created `fastapi1`.
    let probe = w.connect("GET", "/__api__/v1/content?name=fastapi", &key, "");
    assert_eq!(probe.json().as_array().unwrap().len(), 1);
}

/// A galaxy's content names no owner: a galaxy is no account of Connect's. A
/// name is one of its owner's, so equal names stay apart in two galaxies and
/// beside a person's own, and a client that publishes under a name finds only
/// its own content.
#[test]
fn connect_names_no_owner_and_keeps_names_apart() {
    let w = World::start();
    let (pat, bob) = (w.key(&w.pat, None), w.key(&w.bob, None));
    for name in ["analytics", "finance"] {
        let body = json!({"name": name, "owner": "pat"}).to_string();
        let made = w.api("POST", "/api/v1/galaxies", &w.admin, &body);
        assert_eq!(made.status, 201, "{}", made.text());
    }
    let publish = || w.create(&pat, r#"{"name": "sales"}"#);
    let guid = |item: &Value| item["guid"].as_str().unwrap().to_owned();
    let adopt = |galaxy: &str, item: &Value| {
        let name = w.space(&w.pat, &guid(item))["name"].clone();
        let name = name.as_str().unwrap();
        let path = format!("/api/v1/galaxies/{galaxy}/spaces/{name}/adopt");
        w.api("POST", &path, &w.pat, "{}")
    };
    let mut given = Vec::new();
    for galaxy in ["analytics", "finance"] {
        let item = publish();
        assert_ne!(item["owner_guid"], "", "{item}");
        let moved = adopt(galaxy, &item);
        assert_eq!(moved.status, 200, "{}", moved.text());
        given.push(guid(&item));
    }
    assert_ne!(given[0], given[1]);
    for guid in &given {
        let path = format!("/__api__/v1/content/{guid}");
        let read = w.connect("GET", &path, &pat, "");
        assert_eq!(read.status, 200, "{}", read.text());
        let read = read.json();
        assert_eq!(
            (&read["name"], &read["owner_guid"]),
            (&json!("sales"), &json!(""))
        );
        not_found(&w.connect("GET", &path, &bob, ""), "a stranger");
    }
    // Nothing of a galaxy is found by the name, so the next publish makes
    // content of the person, and not a version of a galaxy's.
    let by_name = || {
        w.connect("GET", "/__api__/v1/content?name=sales", &pat, "")
            .json()
    };
    assert_eq!(by_name(), json!([]));
    let own = publish();
    assert!(!given.contains(&guid(&own)));
    assert_eq!(by_name(), json!([own.clone()]));
    // One galaxy holds the name once.
    let twice = adopt("analytics", &own);
    assert_eq!(twice.status, 409, "{}", twice.text());
    assert_eq!(by_name(), json!([own]));
}
