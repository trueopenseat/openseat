//! The built-in `static` type (stage 3b.2): a bundle of finished files is
//! copied into the output by its deployment and served at the space's
//! address with the rules of every published output, after the space's
//! access is checked. With the `connect` feature, the finished HTML of
//! both of Connect's clients, as they recorded it, is published the same
//! way through the Connect extension's converter.
//!
//! The Hub runs in this process behind its real listener, with the
//! `process` backend; the copy is `/bin/cp`.

mod common;

use common::{Reply, http};
use openseat_hub::state::App;
use openseat_hub::{listener, startup};
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::config::HubConfig;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

const PASSWORD: &str = "a password of the test";

struct World {
    runtime: tokio::runtime::Runtime,
    _dir: tempfile::TempDir,
    port: u16,
    app: Arc<App>,
    _stop: tokio::sync::watch::Sender<bool>,
    admin: String,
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

/// A `tar.gz` of regular files and links (`->` in the text).
fn archive(files: &[(&str, &str)]) -> Vec<u8> {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (path, text) in files {
        let mut header = tar::Header::new_gnu();
        if let Some(target) = text.strip_prefix("->") {
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            header.set_link_name(target).unwrap();
            header.set_cksum();
            builder
                .append_data(&mut header, path, std::io::empty())
                .unwrap();
        } else {
            header.set_size(text.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, path, text.as_bytes())
                .unwrap();
        }
    }
    builder.into_inner().unwrap().finish().unwrap()
}

fn project(name: &str, runtime: &str) -> String {
    format!("schema_version = 1\n[space]\nname = \"{name}\"\ntype = \"static\"\n{runtime}")
}

impl World {
    fn start() -> World {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::Builder::new()
            .prefix("ost")
            .tempdir_in("/tmp")
            .unwrap();
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        held.set_nonblocking(true).unwrap();
        let port = held.local_addr().unwrap().port();
        let connect = if cfg!(feature = "connect") {
            "[extensions.connect]\nenabled = true\n"
        } else {
            ""
        };
        let text = format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:{port}\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [access]\ncache_ttl = \"200ms\"\nmax_stale = \"5s\"\n\
             [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n{connect}",
            dir.path().display(),
        );
        let config = HubConfig::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        listener::install_crypto_provider();
        let (app, admin) = runtime.block_on(async {
            let app = startup::build(config, None).await.unwrap();
            startup::recover(&app).await.unwrap();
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
        World {
            runtime,
            _dir: dir,
            port,
            app,
            _stop: stop,
            admin,
        }
    }

    fn api(&self, token: &str, method: &str, path: &str, body: Option<&[u8]>) -> Reply {
        self.api_with(token, method, path, body, &[])
    }

    fn api_with(
        &self,
        token: &str,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        more: &[(&str, &str)],
    ) -> Reply {
        let bearer = format!("Bearer {token}");
        let mut headers = vec![
            ("Authorization", bearer.as_str()),
            ("Content-Type", "application/json"),
        ];
        headers.extend_from_slice(more);
        http(self.port, method, "localhost", path, &headers, body)
    }

    fn user(&self, name: &str) -> String {
        let body = serde_json::json!({ "name": name, "role": "publisher" }).to_string();
        let reply = self.api(&self.admin, "POST", "/api/v1/users", Some(body.as_bytes()));
        assert_eq!(reply.status, 201, "{}", reply.text());
        let otp = reply.json()["one_time_password"]
            .as_str()
            .unwrap()
            .to_owned();
        self.runtime
            .block_on(token_for(&self.app, name, &otp, false))
    }

    fn create(&self, name: &str) {
        let body = serde_json::json!({ "name": name }).to_string();
        let reply = self.api(&self.admin, "POST", "/api/v1/spaces", Some(body.as_bytes()));
        assert_eq!(reply.status, 201, "{}", reply.text());
    }

    /// Starts a deployment and returns it and its log once it has ended.
    fn deploy(&self, space: &str, body: serde_json::Value) -> (serde_json::Value, String) {
        let body = body.to_string();
        let reply = self.api(
            &self.admin,
            "POST",
            &format!("/api/v1/spaces/{space}/deployments"),
            Some(body.as_bytes()),
        );
        assert_eq!(reply.status, 202, "{}", reply.text());
        let id = reply.json()["id"].as_str().unwrap().to_owned();
        let deadline = Instant::now() + Duration::from_secs(120);
        let ended = loop {
            let shown = self
                .api(
                    &self.admin,
                    "GET",
                    &format!("/api/v1/deployments/{id}"),
                    None,
                )
                .json();
            if matches!(
                shown["state"].as_str().unwrap_or_default(),
                "succeeded" | "failed" | "cancelled"
            ) {
                break shown;
            }
            assert!(
                Instant::now() < deadline,
                "the deployment did not end: {shown}"
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        let log = self
            .api(
                &self.admin,
                "GET",
                &format!("/api/v1/deployments/{id}/log"),
                None,
            )
            .text();
        (ended, log)
    }

    /// Uploads a bundle of the Hub's own form and deploys it.
    fn publish(&self, space: &str, bytes: &[u8]) -> (serde_json::Value, String) {
        let reply = self.api_with(
            &self.admin,
            "POST",
            &format!("/api/v1/spaces/{space}/bundles"),
            Some(bytes),
            &[("Content-Type", "application/gzip")],
        );
        assert!(
            matches!(reply.status, 200 | 201),
            "{}: {}",
            reply.status,
            reply.text()
        );
        let bundle = reply.json()["id"].as_str().unwrap().to_owned();
        self.deploy(space, serde_json::json!({ "bundle_id": bundle }))
    }

    /// A request to the space's address, with `token` if given.
    fn get(&self, space: &str, path: &str, token: Option<&str>) -> Reply {
        let bearer = token.map(|t| format!("Bearer {t}"));
        let mut headers = Vec::new();
        if let Some(bearer) = &bearer {
            headers.push(("Authorization", bearer.as_str()));
        }
        http(
            self.port,
            "GET",
            &format!("{space}.apps.test"),
            path,
            &headers,
            None,
        )
    }

    /// Sets the space's visibility and gives `viewer` the role `viewer`.
    fn share(&self, space: &str, visibility: &str, viewer: Option<&str>) {
        let path = format!("/api/v1/spaces/{space}/access");
        let access = self.api(&self.admin, "GET", &path, None);
        assert_eq!(access.status, 200, "{}", access.text());
        let revision = access.json()["revision"].to_string();
        let rules: Vec<serde_json::Value> = viewer
            .into_iter()
            .map(|user| serde_json::json!({"principal_kind": "user", "principal": user, "role": "viewer"}))
            .collect();
        let body = serde_json::json!({"visibility": visibility, "rules": rules}).to_string();
        let reply = self.api_with(
            &self.admin,
            "PUT",
            &path,
            Some(body.as_bytes()),
            &[("If-Match", revision.as_str())],
        );
        assert_eq!(reply.status, 200, "{}", reply.text());
    }

    /// Waits for the access cache to see a change: `check` holds.
    fn eventually(&self, what: &str, check: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !check() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[test]
fn a_static_bundle_is_copied_at_deployment_and_served_with_the_rules_of_output() {
    let w = World::start();
    let bob = w.user("bob");
    w.create("site");
    let bundle = archive(&[
        (
            "openseat.toml",
            &project(
                "site",
                "[runtime]\ndirectory = \"public\"\nindex = \"home.html\"\n",
            ),
        ),
        ("public/home.html", "<p>STATIC home</p>\n"),
        ("public/css/a.css", "p { color: red }\n"),
        ("public/sub/index.html", "<p>STATIC sub</p>\n"),
        ("public/.well-known/x.txt", "hidden but served\n"),
        ("private.txt", "STATIC outside the directory\n"),
    ]);
    let (ended, log) = w.publish("site", &bundle);
    assert_eq!(ended["state"], "succeeded", "{ended}\n{log}");
    let shown = w.api(&w.admin, "GET", "/api/v1/spaces/site", None).json();
    assert_eq!(shown["type"], "static", "{shown}");
    assert_eq!(shown["kind"], "job", "{shown}");

    // The page, with the headers of every output.
    let page = w.get("site", "/", Some(&w.admin));
    assert_eq!(page.status, 200, "{}", page.text());
    assert!(page.text().contains("STATIC home"), "{}", page.text());
    assert_eq!(page.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(page.header("cache-control"), Some("private, no-cache"));
    assert!(
        page.header("content-type")
            .is_some_and(|t| t.starts_with("text/html")),
        "{:?}",
        page.headers
    );
    assert!(page.header("etag").is_some());
    let css = w.get("site", "/css/a.css", Some(&w.admin));
    assert_eq!(css.status, 200);
    assert!(
        css.header("content-type")
            .is_some_and(|t| t.starts_with("text/css")),
        "{:?}",
        css.headers
    );
    // Below the top, a directory serves its `index.html`.
    let sub = w.get("site", "/sub/", Some(&w.admin));
    assert_eq!(sub.status, 200, "{}", sub.text());
    assert!(sub.text().contains("STATIC sub"));
    assert_eq!(
        w.get("site", "/.well-known/x.txt", Some(&w.admin)).status,
        200
    );
    // Only the directory is served: not the files beside it, not the
    // project file.
    for path in ["/private.txt", "/openseat.toml", "/public/home.html"] {
        let reply = w.get("site", path, Some(&w.admin));
        assert_eq!(reply.status, 404, "{path}");
        assert!(!reply.text().contains("STATIC outside"), "{path}");
    }
    for path in [
        "/../private.txt",
        "/%2e%2e/private.txt",
        "/sub/..%2f..%2fprivate.txt",
    ] {
        let reply = w.get("site", path, Some(&w.admin));
        assert!(
            matches!(reply.status, 400 | 404),
            "{path}: {}",
            reply.status
        );
        assert!(!reply.text().contains("STATIC outside"), "{path}");
    }
    // Only reading.
    let bearer = format!("Bearer {}", w.admin);
    let posted = http(
        w.port,
        "POST",
        "site.apps.test",
        "/",
        &[("Authorization", bearer.as_str())],
        None,
    );
    assert_eq!(posted.status, 405);
    // The Hub host serves no output.
    let on_hub = w.api(&w.admin, "GET", "/css/a.css", None);
    assert_eq!(on_hub.status, 404);

    // Access as for any space: a private space is not served to someone
    // without a role, nor to nobody.
    let denied = w.get("site", "/", Some(&bob));
    assert_eq!(denied.status, 403, "{}", denied.text());
    assert!(!denied.text().contains("STATIC"));
    let anonymous = w.get("site", "/", None);
    assert!(
        matches!(anonymous.status, 302 | 401 | 403),
        "{}",
        anonymous.status
    );
    assert!(!anonymous.text().contains("STATIC"));
    // A viewer reads it.
    w.share("site", "private", Some("bob"));
    w.eventually("bob became a viewer", || {
        w.get("site", "/", Some(&bob)).status == 200
    });
    // A space for all users is served to every signed-in user, and to
    // nobody else. (The `process` backend offers no public spaces.)
    let carol = w.user("carol");
    assert_eq!(w.get("site", "/", Some(&carol)).status, 403);
    w.share("site", "all_users", None);
    w.eventually("the space opened to all users", || {
        w.get("site", "/", Some(&carol)).status == 200
    });
    let shared = w.get("site", "/", Some(&carol));
    assert!(shared.text().contains("STATIC home"));
    assert_eq!(shared.header("cache-control"), Some("private, no-cache"));
    let anonymous = w.get("site", "/", None);
    assert_ne!(anonymous.status, 200);
    assert!(!anonymous.text().contains("STATIC"));
}

#[test]
fn a_link_or_a_missing_page_fails_the_deployment_and_serves_nothing() {
    let w = World::start();
    // A link inside the bundle is copied as a link, and the output's check
    // refuses it.
    w.create("linked");
    let bundle = archive(&[
        ("openseat.toml", &project("linked", "")),
        ("index.html", "<p>STATIC linked</p>\n"),
        ("other.html", "->index.html"),
    ]);
    let (ended, log) = w.publish("linked", &bundle);
    assert_eq!(ended["state"], "failed", "{ended}\n{log}");
    assert_eq!(
        ended["error"]["code"], "run.output_refused",
        "{ended}\n{log}"
    );
    let reply = w.get("linked", "/", Some(&w.admin));
    assert_ne!(reply.status, 200);
    assert!(!reply.text().contains("STATIC"));

    // A page the project names that the bundle lacks fails the plan.
    w.create("pageless");
    let bundle = archive(&[
        (
            "openseat.toml",
            &project("pageless", "[runtime]\nindex = \"home.html\"\n"),
        ),
        ("index.html", "<p>STATIC</p>\n"),
    ]);
    let (ended, log) = w.publish("pageless", &bundle);
    assert_eq!(ended["state"], "failed", "{ended}\n{log}");
    assert_eq!(
        ended["error"]["code"], "plan.invalid_project_file",
        "{ended}\n{log}"
    );
    assert!(
        ended["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("home.html")),
        "{ended}"
    );

    // A directory that leaves the bundle is not a setting.
    w.create("outside");
    let bundle = archive(&[
        (
            "openseat.toml",
            &project("outside", "[runtime]\ndirectory = \"..\"\n"),
        ),
        ("index.html", "<p>STATIC</p>\n"),
    ]);
    let (ended, log) = w.publish("outside", &bundle);
    assert_eq!(ended["state"], "failed", "{ended}\n{log}");
    assert_eq!(ended["error"]["phase"], "plan", "{ended}\n{log}");
}

/// The recorded finished HTML of both of Connect's clients, through the
/// foreign-bundle API and the Connect converter.
#[cfg(feature = "connect")]
#[test]
fn finished_html_from_connects_clients_is_converted_and_served() {
    let w = World::start();
    let viewer = w.user("viewer");
    for (fixture, prefix, members) in [
        (
            "py-static",
            "",
            &["manifest.json", "index.html", "other.html", "img/a.svg"][..],
        ),
        (
            "r-static",
            "./",
            &["manifest.json", "index.html", "img/a.svg"][..],
        ),
    ] {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../openseat-ext-connect/tests/fixtures")
            .join(fixture)
            .join("archive");
        let read: Vec<(String, String)> = members
            .iter()
            .map(|m| {
                (
                    format!("{prefix}{m}"),
                    std::fs::read_to_string(dir.join(m)).unwrap(),
                )
            })
            .collect();
        let files: Vec<(&str, &str)> = read.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
        w.create(fixture);
        let reply = w.api_with(
            &w.admin,
            "POST",
            &format!("/api/v1/spaces/{fixture}/foreign-bundles?format=connect"),
            Some(&archive(&files)),
            &[("Content-Type", "application/gzip")],
        );
        assert_eq!(reply.status, 201, "{}", reply.text());
        let held = reply.json()["id"].as_str().unwrap().to_owned();
        let (ended, log) = w.deploy(fixture, serde_json::json!({ "foreign_bundle_id": held }));
        assert_eq!(ended["state"], "succeeded", "{fixture}: {ended}\n{log}");
        assert!(
            log.contains("Connect bundle of mode `static`"),
            "{fixture}: {log}"
        );
        assert!(
            log.contains("manifest.json and the generated openseat.toml included"),
            "{fixture}: {log}"
        );
        let shown = w
            .api(&w.admin, "GET", &format!("/api/v1/spaces/{fixture}"), None)
            .json();
        assert_eq!(shown["type"], "static", "{shown}");

        let index = std::fs::read_to_string(dir.join("index.html")).unwrap();
        let page = w.get(fixture, "/", Some(&w.admin));
        assert_eq!(page.status, 200, "{fixture}: {}", page.text());
        assert_eq!(page.text(), index, "{fixture}");
        let image = w.get(fixture, "/img/a.svg", Some(&w.admin));
        assert_eq!(image.status, 200, "{fixture}");
        assert!(
            image
                .header("content-type")
                .is_some_and(|t| t.starts_with("image/svg+xml")),
            "{fixture}: {:?}",
            image.headers
        );
        // What the documentation says: the manifest is served too.
        assert_eq!(w.get(fixture, "/manifest.json", Some(&w.admin)).status, 200);
        // Access applies to a converted space as to any.
        assert_eq!(w.get(fixture, "/", Some(&viewer)).status, 403, "{fixture}");
    }
}
