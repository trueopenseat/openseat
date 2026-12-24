//! Stage 3b, step 1: the Hub API additions, without the extension. The
//! Hub runs inside this process behind its real listener, with the
//! `process` backend, a clock the test moves, a converter of the test for
//! the format `test`, and the real `openseat` CLI. The converter turns an
//! archive with `manifest.json` into a `script-bash` bundle; the Connect
//! converter is a later piece.
//!
//! The scripts need bash.

mod common;

use common::{Jar, Reply, cli_command, http};
use openseat_hub::state::App;
use openseat_hub::{listener, startup};
use openseat_store::model::{AccessRule, Principal, SpaceRole};
use openseat_store::repo::{AccessRepo, SpaceRepo, UserRepo};
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::config::HubConfig;
use openseat_types::foreign::{Conversion, ForeignConverter, Lock, ReadFile, Refusal};
use openseat_types::ports::FileEntry;
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PASSWORD: &str = "a password of the test";
const LIMIT: usize = 64 * 1024;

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
    fn forward(&self, by: Duration) {
        let by = i64::try_from(by.as_millis()).unwrap();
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

/// Converts an archive with `manifest.json` into a `script-bash` bundle
/// of its other files.
struct TestConverter;

impl ForeignConverter for TestConverter {
    fn format(&self) -> &str {
        "test"
    }

    fn describe(&self, files: &[FileEntry], read: ReadFile<'_>) -> Result<Conversion, Refusal> {
        if read("manifest.json", 1024).is_none() {
            return Err(Refusal::new(
                openseat_types::ErrorCode::ConnectManifestInvalid,
                "there is no manifest.json",
            ));
        }
        Ok(Conversion {
            content_type: "script-bash".into(),
            type_settings: BTreeMap::new(),
            interpreter: None,
            add_files: Vec::new(),
            keep_files: files
                .iter()
                .map(|f| f.path.clone())
                .filter(|p| p != "manifest.json")
                .collect(),
            lock: Lock::None,
            notes: vec!["converted by the test converter".into()],
        })
    }
}

struct World {
    runtime: tokio::runtime::Runtime,
    dir: tempfile::TempDir,
    port: u16,
    app: Arc<App>,
    clock: Arc<MovedClock>,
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

fn code(reply: &Reply) -> String {
    reply.json()["code"]
        .as_str()
        .unwrap_or_else(|| panic!("no code in {}", reply.text()))
        .to_owned()
}

/// A `tar.gz` as a Connect client writes it: `./` before every name,
/// directories as members.
fn archive(files: &[(&str, &str)]) -> Vec<u8> {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    let mut dir = tar::Header::new_gnu();
    dir.set_entry_type(tar::EntryType::Directory);
    dir.set_size(0);
    dir.set_mode(0o755);
    dir.set_cksum();
    builder
        .append_data(&mut dir.clone(), "./", std::io::empty())
        .unwrap();
    for (path, text) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(if path.ends_with(".sh") { 0o755 } else { 0o644 });
        header.set_cksum();
        builder
            .append_data(&mut header, format!("./{path}"), text.as_bytes())
            .unwrap();
    }
    builder
        .append_data(&mut dir, "./data/", std::io::empty())
        .unwrap();
    builder.into_inner().unwrap().finish().unwrap()
}

/// The archive of a script that prints `hello`, with a project file of
/// its own, which the Hub replaces.
fn script_archive() -> Vec<u8> {
    archive(&[
        ("manifest.json", "{\"version\": 1}"),
        (
            "openseat.toml",
            "schema_version = 1\n[space]\nname = \"elsewhere\"\ntype = \"fastapi\"\n",
        ),
        ("main.sh", "#!/bin/bash\necho hello\n"),
    ])
}

/// An archive with one member of a special kind.
fn archive_with(entry: tar::EntryType, link: Option<&str>) -> Vec<u8> {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    let manifest = "{}";
    let mut header = tar::Header::new_gnu();
    header.set_size(manifest.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    builder
        .append_data(&mut header, "manifest.json", manifest.as_bytes())
        .unwrap();
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(entry);
    header.set_size(0);
    header.set_mode(0o644);
    if let Some(link) = link {
        header.set_link_name(link).unwrap();
    }
    header.set_cksum();
    builder
        .append_data(&mut header, "odd", std::io::empty())
        .unwrap();
    builder.into_inner().unwrap().finish().unwrap()
}

impl World {
    fn start() -> World {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::Builder::new()
            .prefix("osf")
            .tempdir_in("/tmp")
            .unwrap();
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        held.set_nonblocking(true).unwrap();
        let port = held.local_addr().unwrap().port();
        let text = format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:{port}\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [limits]\nbundle_size = \"64KiB\"\n\
             [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\n[safeguards]\nallow_unprotected = true\n",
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
        let (app, admin) = runtime.block_on(async {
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
            // The table of converters is empty in production; this test
            // adds its own.
            app.deployer.add_converter(Arc::new(TestConverter));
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
            dir,
            port,
            app,
            clock,
            _stop: stop,
            admin,
        }
    }

    fn api(&self, token: &str, method: &str, path: &str, json: Option<&str>) -> Reply {
        self.api_with(token, method, path, json, &[])
    }

    fn api_with(
        &self,
        token: &str,
        method: &str,
        path: &str,
        json: Option<&str>,
        more: &[(&str, &str)],
    ) -> Reply {
        let bearer = format!("Bearer {token}");
        let mut headers = vec![("Authorization", bearer.as_str())];
        headers.extend_from_slice(more);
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

    /// A publisher made by the administrator; returns their token.
    fn user(&self, name: &str) -> String {
        let body = serde_json::json!({ "name": name, "role": "publisher" });
        let reply = self.api(
            &self.admin,
            "POST",
            "/api/v1/users",
            Some(&body.to_string()),
        );
        assert_eq!(reply.status, 201, "{}", reply.text());
        let otp = reply.json()["one_time_password"]
            .as_str()
            .unwrap()
            .to_owned();
        self.runtime
            .block_on(token_for(&self.app, name, &otp, false))
    }

    fn grant(&self, space: &str, user: &str, role: SpaceRole) {
        self.runtime.block_on(async {
            let space = self.app.store.space_by_name(space).await.unwrap().unwrap();
            let user = self.app.store.user_by_name(user).await.unwrap().unwrap();
            self.app
                .store
                .put_access_rule(&AccessRule {
                    created_at: real_ms(),
                    space_id: space.id,
                    principal: Principal::User(user.id),
                    role,
                    galaxy_bound: false,
                })
                .await
                .unwrap();
        });
    }

    fn create(&self, token: &str, body: serde_json::Value) -> Reply {
        self.api(token, "POST", "/api/v1/spaces", Some(&body.to_string()))
    }

    fn space(&self, token: &str, name: &str) -> serde_json::Value {
        let reply = self.api(token, "GET", &format!("/api/v1/spaces/{name}"), None);
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()
    }

    /// `PATCH /spaces/{name}` with the revision just read.
    fn patch(&self, token: &str, name: &str, body: &str) -> Reply {
        let revision = self.space(token, name)["revision"].to_string();
        self.api_with(
            token,
            "PATCH",
            &format!("/api/v1/spaces/{name}"),
            Some(body),
            &[("If-Match", revision.as_str())],
        )
    }

    fn upload(&self, token: &str, space: &str, format: &str, bytes: &[u8]) -> Reply {
        let bearer = format!("Bearer {token}");
        http(
            self.port,
            "POST",
            "localhost",
            &format!("/api/v1/spaces/{space}/foreign-bundles?format={format}"),
            &[
                ("Authorization", bearer.as_str()),
                ("Content-Type", "application/gzip"),
            ],
            Some(bytes),
        )
    }

    /// Starts a deployment and waits for it to end. Returns it.
    fn deploy(&self, token: &str, space: &str, body: serde_json::Value) -> serde_json::Value {
        let reply = self.api(
            token,
            "POST",
            &format!("/api/v1/spaces/{space}/deployments"),
            Some(&body.to_string()),
        );
        assert_eq!(reply.status, 202, "{}", reply.text());
        let id = reply.json()["id"].as_str().unwrap().to_owned();
        self.until_over(token, &format!("/api/v1/deployments/{id}"), "deployment")
    }

    /// Reads `path` until its `state` is over.
    fn until_over(&self, token: &str, path: &str, what: &str) -> serde_json::Value {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let shown = self.api(token, "GET", path, None).json();
            let state = shown["state"].as_str().unwrap_or_default();
            if matches!(state, "succeeded" | "failed" | "cancelled") {
                return shown;
            }
            assert!(Instant::now() < deadline, "the {what} did not end: {shown}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The real CLI with `token`, in `dir`.
    fn cli(&self, token: &str, dir: &Path, args: &[&str]) -> common::Ran {
        let config = self.dir.path().join("cli");
        std::fs::create_dir_all(&config).unwrap();
        let mut command = cli_command(&config, args);
        command
            .current_dir(dir)
            .env("OPENSEAT_SERVER", format!("http://localhost:{}", self.port))
            .env("OPENSEAT_TOKEN", token);
        common::run(command, None)
    }

    /// A project of one bash script, with `retries`.
    fn project(&self, name: &str, retries: u32) -> PathBuf {
        let dir = self.dir.path().join(format!("{name}-{retries}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("openseat.toml"),
            format!(
                "schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"script-bash\"\n\n\
                 [job]\nretries = {retries}\n"
            ),
        )
        .unwrap();
        std::fs::write(dir.join("main.sh"), "#!/bin/bash\necho hello\n").unwrap();
        dir
    }

    fn browser_sign_in(&self, user: &str) -> Jar {
        let form = format!(
            "username={user}&password={}&return=%2F",
            PASSWORD.replace(' ', "+")
        );
        let origin = format!("http://localhost:{}", self.port);
        let reply = http(
            self.port,
            "POST",
            "localhost",
            "/auth/signin",
            &[
                ("Content-Type", "application/x-www-form-urlencoded"),
                ("Origin", &origin),
            ],
            Some(form.as_bytes()),
        );
        assert_eq!(reply.status, 303, "sign-in failed: {}", reply.text());
        let mut jar = Jar::default();
        jar.take(&reply);
        jar
    }

    fn page(&self, method: &str, path: &str, jar: Option<&Jar>) -> Reply {
        let cookie = jar.map(Jar::header).unwrap_or_default();
        let mut headers = vec![("Accept", "text/html")];
        if jar.is_some() {
            headers.push(("Cookie", cookie.as_str()));
        }
        http(self.port, method, "localhost", path, &headers, None)
    }
}

#[test]
fn a_space_without_a_type_takes_one_from_its_first_deployment() {
    let w = World::start();
    let alice = w.user("alice");
    let reply = w.create(&alice, serde_json::json!({ "name": "report" }));
    assert_eq!(reply.status, 201, "{}", reply.text());
    let created = reply.json();
    assert_eq!(created["type"], "");
    // No kind yet: an empty text, as the type.
    assert_eq!(created["kind"], "", "{created}");
    let listed = w.api(&alice, "GET", "/api/v1/spaces", None).json();
    assert_eq!(listed["items"][0]["type"], "", "{listed}");

    // Nothing deployed yet.
    let bearer = format!("Bearer {alice}");
    let shown = http(
        w.port,
        "GET",
        "report.apps.test",
        "/",
        &[("Authorization", bearer.as_str())],
        None,
    );
    assert_eq!(shown.status, 404, "{}", shown.text());
    assert_eq!(code(&shown), "space.not_deployed");

    // Settings and a schedule wait for a type; a title does not.
    let refused = w.patch(&alice, "report", r#"{"settings": {"job": {"retries": 2}}}"#);
    assert_eq!(refused.status, 409, "{}", refused.text());
    assert_eq!(code(&refused), "space.no_type");
    let refused = w.api(
        &alice,
        "PUT",
        "/api/v1/spaces/report/schedule",
        Some(r#"{"schedule": "0 7 * * *"}"#),
    );
    assert_eq!(refused.status, 409, "{}", refused.text());
    assert_eq!(code(&refused), "space.no_type");
    // A run waits for a type too, and does not say "a service".
    let refused = w.api(&alice, "POST", "/api/v1/spaces/report/runs", None);
    assert_eq!(refused.status, 409, "{}", refused.text());
    assert_eq!(code(&refused), "space.no_type");
    assert!(!refused.text().contains("service"), "{}", refused.text());
    let titled = w.patch(&alice, "report", r#"{"title": "The report"}"#);
    assert_eq!(titled.status, 200, "{}", titled.text());

    // Its page says it has no type yet, and that nothing was deployed.
    let id = created["id"].as_str().unwrap().to_owned();
    let jar = w.browser_sign_in("alice");
    let shown = w.page("GET", &format!("/auth/spaces/{id}"), Some(&jar));
    assert_eq!(shown.status, 200, "{}", shown.text());
    let text = shown.text();
    assert!(text.contains("none yet"), "{text}");
    assert!(text.contains("None yet."), "{text}");
    assert!(!text.contains("service"), "{text}");

    // The first deployment, from a held archive, gives it its type.
    let reply = w.upload(&alice, "report", "test", &script_archive());
    assert_eq!(reply.status, 201, "{}", reply.text());
    let held = reply.json()["id"].as_str().unwrap().to_owned();
    let ended = w.deploy(
        &alice,
        "report",
        serde_json::json!({ "foreign_bundle_id": held }),
    );
    assert_eq!(ended["state"], "succeeded", "{ended}");
    let shown = w.space(&alice, "report");
    assert_eq!(shown["type"], "script-bash");
    assert_eq!(shown["kind"], "job");
    assert_eq!(shown["title"], "The report");

    // The deployment's log: `convert` comes before `plan`, and the
    // archive's project file was replaced.
    let id = ended["id"].as_str().unwrap();
    let log = w
        .api(
            &alice,
            "GET",
            &format!("/api/v1/deployments/{id}/log"),
            None,
        )
        .text();
    let convert = log.find("\"name\":\"convert\"").expect(&log);
    let plan = log.find("\"name\":\"plan\"").expect(&log);
    assert!(convert < plan, "{log}");
    assert!(
        log.contains("the archive's `openseat.toml` was replaced by a generated one"),
        "{log}"
    );

    // The Hub's CLI deploys to it again.
    let dir = w.project("report", 1);
    let ran = w.cli(&alice, &dir, &["deploy"]);
    assert_eq!(ran.code, 0, "{}", ran.all());
    assert_eq!(w.space(&alice, "report")["active_version"], 2);
}

#[test]
fn external_names_are_one_per_owner_and_external_ids_are_never_given_again() {
    let w = World::start();
    let alice = w.user("alice");
    let bob = w.user("bob");
    let make = |token: &str, name: &str, external: &str| {
        w.create(
            token,
            serde_json::json!({ "name": name, "external": { "name": external } }),
        )
    };
    let first = make(&alice, "sales-a", "Sales");
    assert_eq!(first.status, 201, "{}", first.text());
    let taken = make(&alice, "sales-b", "Sales");
    assert_eq!(taken.status, 409, "{}", taken.text());
    assert_eq!(code(&taken), "space.external_name_taken");
    let other = make(&bob, "sales-c", "Sales");
    assert_eq!(other.status, 201, "{}", other.text());
    let empty_one = make(&alice, "empty-a", "");
    assert_eq!(empty_one.status, 201, "{}", empty_one.text());
    let empty_two = make(&alice, "empty-b", "");
    assert_eq!(empty_two.status, 201, "{}", empty_two.text());

    let ids: Vec<i64> = [&first, &other, &empty_one, &empty_two]
        .iter()
        .map(|r| r.json()["external"]["id"].as_i64().unwrap())
        .collect();
    let mut distinct = ids.clone();
    distinct.sort_unstable();
    distinct.dedup();
    assert_eq!(distinct.len(), ids.len(), "{ids:?}");

    // A deleted space's id is not given again.
    let gone = w.api(&alice, "DELETE", "/api/v1/spaces/empty-b", None);
    assert!(gone.status == 204 || gone.status == 200, "{}", gone.text());
    let next = make(&alice, "empty-c", "");
    assert_eq!(next.status, 201, "{}", next.text());
    let id = next.json()["external"]["id"].as_i64().unwrap();
    assert!(ids.iter().all(|old| id > *old), "{id} after {ids:?}");
}

#[test]
fn the_lookup_of_a_client_lists_a_space_for_its_owner_and_collaborators_only() {
    let w = World::start();
    let alice = w.user("alice");
    let bob = w.user("bob");
    let carol = w.user("carol");
    let dave = w.user("dave");
    let reply = w.create(
        &alice,
        serde_json::json!({ "name": "report", "external": { "name": "Report" } }),
    );
    assert_eq!(reply.status, 201, "{}", reply.text());
    let id = reply.json()["id"].as_str().unwrap().to_owned();
    w.grant("report", "bob", SpaceRole::Collaborator);
    w.grant("report", "carol", SpaceRole::Viewer);
    let path = format!("/api/v1/spaces?id={id}&external=true&role=collaborator");
    for (token, expected) in [(&alice, 1), (&bob, 1), (&carol, 0), (&dave, 0)] {
        let listed = w.api(token, "GET", &path, None);
        assert_eq!(listed.status, 200, "{}", listed.text());
        let items = listed.json()["items"].as_array().unwrap().len();
        assert_eq!(items, expected, "{}", listed.text());
    }
    // `owner=me` is the caller.
    let mine = w.api(&bob, "GET", "/api/v1/spaces?owner=me", None).json();
    assert_eq!(mine["items"].as_array().unwrap().len(), 0, "{mine}");
    let by_name = w
        .api(&alice, "GET", "/api/v1/spaces?external_name=Report", None)
        .json();
    assert_eq!(by_name["items"][0]["name"], "report", "{by_name}");
    // `name` is the exact name, never part of another.
    let reply = w.create(&alice, serde_json::json!({ "name": "report-2" }));
    assert_eq!(reply.status, 201, "{}", reply.text());
    for (token, query, expected) in [
        (&alice, "name=report", 1),
        (&alice, "name=repor", 0),
        (&alice, "name=report-2", 1),
        (&bob, "name=report&role=collaborator", 1),
        (&carol, "name=report&role=collaborator", 0),
        (&dave, "name=report", 0),
    ] {
        let listed = w.api(token, "GET", &format!("/api/v1/spaces?{query}"), None);
        assert_eq!(listed.status, 200, "{}", listed.text());
        let items = listed.json()["items"].as_array().unwrap().clone();
        assert_eq!(items.len(), expected, "{query}: {items:?}");
        if let Some(item) = items.first() {
            assert_eq!(item["name"], query.split(['=', '&']).nth(1).unwrap());
        }
    }
}

#[test]
fn keep_settings_leaves_changed_settings_and_the_owners_approval_of_them_alone() {
    let w = World::start();
    let alice = w.user("alice");
    let bob = w.user("bob");
    let retries = |w: &World| w.space(&alice, "report")["settings"]["job"]["retries"].clone();
    let approval = |w: &World| w.space(&alice, "report")["owner_approval"].clone();
    let parts = |approval: &serde_json::Value| -> Vec<String> {
        approval["changed"]
            .as_array()
            .map(|parts| {
                parts
                    .iter()
                    .map(|p| p["part"].as_str().unwrap().to_owned())
                    .collect()
            })
            .unwrap_or_default()
    };

    let dir = w.project("report", 1);
    let ran = w.cli(&alice, &dir, &["deploy"]);
    assert_eq!(ran.code, 0, "{}", ran.all());
    w.grant("report", "bob", SpaceRole::Collaborator);
    let shown = approval(&w);
    if shown["approved"] != true {
        let state = shown["current_state"].as_str().unwrap();
        let reply = w.api(
            &alice,
            "POST",
            "/api/v1/spaces/report/owner-approval",
            Some(&format!(r#"{{"state":"{state}"}}"#)),
        );
        assert_eq!(reply.status, 200, "{}", reply.text());
    }
    assert_eq!(approval(&w)["approved"], true);

    // A collaborator changes a setting.
    let patched = w.patch(&bob, "report", r#"{"settings": {"job": {"retries": 3}}}"#);
    assert_eq!(patched.status, 200, "{}", patched.text());
    assert_eq!(retries(&w), 3);
    assert_eq!(parts(&approval(&w)), ["settings"]);

    // The owner deploys with --keep-settings: the change stays, and so
    // does its want of approval.
    let ran = w.cli(&alice, &dir, &["deploy", "--keep-settings"]);
    assert_eq!(ran.code, 0, "{}", ran.all());
    assert_eq!(retries(&w), 3);
    let shown = approval(&w);
    assert_eq!(shown["approved"], false, "{shown}");
    assert_eq!(parts(&shown), ["settings"], "{shown}");

    // The same with a rollback that keeps the settings.
    let reply = w.api(
        &alice,
        "POST",
        "/api/v1/spaces/report/versions/1/activate",
        Some(r#"{"keep_settings": true}"#),
    );
    assert_eq!(reply.status, 202, "{}", reply.text());
    let change = reply.json()["id"].as_str().unwrap().to_owned();
    let ended = w.until_over(&alice, &format!("/api/v1/changes/{change}"), "change");
    assert_eq!(ended["state"], "succeeded", "{ended}");
    assert_eq!(retries(&w), 3);
    let shown = approval(&w);
    assert_eq!(parts(&shown), ["settings"], "{shown}");

    // Without it the project file wins, and the owner's deployment
    // approves version and settings.
    let ran = w.cli(&alice, &dir, &["deploy"]);
    assert_eq!(ran.code, 0, "{}", ran.all());
    assert_eq!(retries(&w), 1);
    let shown = approval(&w);
    assert_eq!(shown["approved"], true, "{shown}");
}

#[test]
fn foreign_bundles_are_checked_held_once_and_for_an_hour() {
    let w = World::start();
    let alice = w.user("alice");
    let reply = w.create(&alice, serde_json::json!({ "name": "report" }));
    assert_eq!(reply.status, 201, "{}", reply.text());

    let unknown = w.upload(&alice, "report", "zip", &script_archive());
    assert_eq!(unknown.status, 400, "{}", unknown.text());
    assert_eq!(code(&unknown), "foreign.format_unknown");

    // Stage 1's checks.
    let mut large = Vec::new();
    let mut seed: u32 = 7;
    while large.len() < LIMIT + 4096 {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        large.push((seed >> 16) as u8);
    }
    let big = archive(&[
        ("manifest.json", "{}"),
        (
            "noise",
            &large
                .iter()
                .map(|b| char::from(b'a' + b % 26))
                .collect::<String>(),
        ),
    ]);
    let mut padded = big.clone();
    padded.extend(std::iter::repeat_n(0u8, LIMIT));
    for (what, bytes) in [
        ("too large", padded),
        (
            "a link outside",
            archive_with(tar::EntryType::Symlink, Some("../../etc/passwd")),
        ),
        ("a device", archive_with(tar::EntryType::Char, None)),
    ] {
        let refused = w.upload(&alice, "report", "test", &bytes);
        assert_eq!(refused.status, 400, "{what}: {}", refused.text());
        assert_eq!(code(&refused), "deploy.bundle_rejected", "{what}");
    }
    let nothing = w.runtime.block_on(async {
        use openseat_store::repo::ForeignBundleRepo;
        w.app.store.list_foreign_bundles().await.unwrap()
    });
    assert!(nothing.is_empty(), "{nothing:?}");

    // `./` names and directory members are taken; a second upload
    // replaces the first.
    let first = w.upload(&alice, "report", "test", &script_archive());
    assert_eq!(first.status, 201, "{}", first.text());
    let first = first.json()["id"].as_str().unwrap().to_owned();
    let second = w.upload(&alice, "report", "test", &script_archive());
    assert_eq!(second.status, 201, "{}", second.text());
    let second = second.json()["id"].as_str().unwrap().to_owned();
    let path = "/api/v1/spaces/report/deployments";
    let replaced = w.api(
        &alice,
        "POST",
        path,
        Some(&serde_json::json!({ "foreign_bundle_id": first }).to_string()),
    );
    assert_eq!(replaced.status, 404, "{}", replaced.text());
    assert_eq!(code(&replaced), "foreign.not_held");

    // An hour later it is not held.
    w.clock.forward(Duration::from_secs(3601));
    let late = w.api(
        &alice,
        "POST",
        path,
        Some(&serde_json::json!({ "foreign_bundle_id": second }).to_string()),
    );
    assert_eq!(late.status, 404, "{}", late.text());
    assert_eq!(code(&late), "foreign.not_held");
}

#[test]
fn several_secrets_change_in_one_change_or_not_at_all() {
    let w = World::start();
    let alice = w.user("alice");
    let dir = w.project("report", 1);
    let ran = w.cli(&alice, &dir, &["deploy"]);
    assert_eq!(ran.code, 0, "{}", ran.all());
    let one = w.api(
        &alice,
        "PUT",
        "/api/v1/spaces/report/secrets/OLD",
        Some(r#"{"value": "x"}"#),
    );
    assert_eq!(one.status, 202, "{}", one.text());
    let id = one.json()["id"].as_str().unwrap().to_owned();
    w.until_over(&alice, &format!("/api/v1/changes/{id}"), "change");
    let revision = || {
        w.runtime.block_on(async {
            w.app
                .store
                .space_by_name("report")
                .await
                .unwrap()
                .unwrap()
                .secrets_revision
        })
    };
    let names = || -> Vec<String> {
        w.api(&alice, "GET", "/api/v1/spaces/report/secrets", None)
            .json()["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap().to_owned())
            .collect()
    };
    let before = revision();

    // A reserved name refuses the whole request.
    let refused = w.api(
        &alice,
        "PUT",
        "/api/v1/spaces/report/secrets",
        Some(r#"{"set": {"API_KEY": "a", "OPENSEAT_X": "b"}, "unset": ["OLD"]}"#),
    );
    assert_eq!(refused.status, 400, "{}", refused.text());
    assert_eq!(code(&refused), "settings.reserved_name");
    assert_eq!(names(), ["OLD"]);
    assert_eq!(revision(), before);

    let reply = w.api(
        &alice,
        "PUT",
        "/api/v1/spaces/report/secrets",
        Some(r#"{"set": {"API_KEY": "a", "TOKEN": "b"}, "unset": ["OLD"]}"#),
    );
    assert_eq!(reply.status, 202, "{}", reply.text());
    let id = reply.json()["id"].as_str().unwrap().to_owned();
    let ended = w.until_over(&alice, &format!("/api/v1/changes/{id}"), "change");
    assert_eq!(ended["state"], "succeeded", "{ended}");
    assert_eq!(names(), ["API_KEY", "TOKEN"]);
    assert_eq!(revision(), before + 1);

    // One name that is not set, to remove: the change succeeds and
    // changes nothing.
    let reply = w.api(
        &alice,
        "PUT",
        "/api/v1/spaces/report/secrets",
        Some(r#"{"unset": ["NOT_SET"]}"#),
    );
    assert_eq!(reply.status, 202, "{}", reply.text());
    let id = reply.json()["id"].as_str().unwrap().to_owned();
    let ended = w.until_over(&alice, &format!("/api/v1/changes/{id}"), "change");
    assert_eq!(ended["state"], "succeeded", "{ended}");
    assert_eq!(revision(), before + 1);

    // At most 100 names.
    let many: Vec<String> = (0..101).map(|n| format!("S{n}")).collect();
    let body = serde_json::json!({ "unset": many }).to_string();
    let refused = w.api(&alice, "PUT", "/api/v1/spaces/report/secrets", Some(&body));
    assert_eq!(refused.status, 400, "{}", refused.text());
    assert_eq!(code(&refused), "request.invalid");
}

#[test]
fn the_page_of_a_space_shows_each_person_what_their_role_allows() {
    let w = World::start();
    let alice = w.user("alice");
    let _bob = w.user("bob");
    let _carol = w.user("carol");
    let _dave = w.user("dave");
    let dir = w.project("report", 1);
    let ran = w.cli(&alice, &dir, &["deploy"]);
    assert_eq!(ran.code, 0, "{}", ran.all());
    w.grant("report", "bob", SpaceRole::Collaborator);
    w.grant("report", "carol", SpaceRole::Viewer);
    let id = w.space(&alice, "report")["id"].as_str().unwrap().to_owned();
    let page = format!("/auth/spaces/{id}");

    // Not signed in: to the sign-in page and back, from below too.
    for path in [page.clone(), format!("{page}/logs")] {
        let away = w.page("GET", &path, None);
        assert_eq!(away.status, 303, "{}", away.text());
        let to = away.header("location").unwrap();
        assert_eq!(
            to,
            format!("/auth/signin?return=%2Fauth%2Fspaces%2F{id}"),
            "{path}"
        );
    }

    for user in ["alice", "bob"] {
        let jar = w.browser_sign_in(user);
        for path in [page.clone(), format!("{page}/access")] {
            let shown = w.page("GET", &path, Some(&jar));
            assert_eq!(shown.status, 200, "{user}: {}", shown.text());
            let text = shown.text();
            assert!(text.contains("report"), "{text}");
            assert!(text.contains("http://report.apps.test"), "{text}");
            assert!(text.contains("script-bash"), "{text}");
            assert!(text.contains("Deployments"), "{text}");
            assert!(text.contains("openseat logs -s report"), "{text}");
            // The newest log's lines.
            assert!(text.contains("Log of the newest deployment"), "{text}");
        }
        // A form of the Hub's own pages would carry its origin.
        let origin = format!("http://localhost:{}", w.port);
        let posted = http(
            w.port,
            "POST",
            "localhost",
            &page,
            &[("Cookie", &jar.header()), ("Origin", &origin)],
            None,
        );
        assert_eq!(posted.status, 405, "{}", posted.text());
    }

    let viewer = w.browser_sign_in("carol");
    let shown = w.page("GET", &page, Some(&viewer));
    assert_eq!(shown.status, 200, "{}", shown.text());
    let text = shown.text();
    assert!(text.contains("report.apps.test"), "{text}");
    assert!(!text.contains("Deployments"), "{text}");
    assert!(!text.contains("script-bash"), "{text}");

    let stranger = w.browser_sign_in("dave");
    let missing = w.page("GET", &page, Some(&stranger));
    let unknown = w.page(
        "GET",
        &format!("/auth/spaces/{}", openseat_types::id::SpaceId::new()),
        Some(&stranger),
    );
    assert_eq!(missing.status, 404);
    assert_eq!(unknown.status, 404);
    // The same page: nothing says the space exists.
    let strip = |r: &Reply| {
        let text = r.text();
        text.split("<footer>").next().unwrap_or_default().to_owned()
    };
    assert_eq!(strip(&missing), strip(&unknown));
}

#[test]
fn the_interpreters_are_listed_without_their_paths() {
    let w = World::start();
    let alice = w.user("alice");
    let reply = w.api(&alice, "GET", "/api/v1/interpreters", None);
    assert_eq!(reply.status, 200, "{}", reply.text());
    let shown = reply.json();
    assert_eq!(shown["python"][0]["version"], "3.13", "{shown}");
    assert!(!reply.text().contains("/usr/bin/python3"), "{shown}");
}

#[test]
fn a_space_without_a_type_made_for_a_client_is_cleaned_up_a_day_after_its_last_upload() {
    let w = World::start();
    let alice = w.user("alice");
    for (name, external) in [
        ("early", Some("Early")),
        ("uploaded", Some("Up")),
        ("own", None),
    ] {
        let mut body = serde_json::json!({ "name": name });
        if let Some(external) = external {
            body["external"] = serde_json::json!({ "name": external });
        }
        let reply = w.create(&alice, body);
        assert_eq!(reply.status, 201, "{}", reply.text());
    }
    let hour = Duration::from_secs(3600);
    w.clock.forward(hour * 23);
    let reply = w.upload(&alice, "uploaded", "test", &script_archive());
    assert_eq!(reply.status, 201, "{}", reply.text());
    w.clock.forward(hour * 2);
    let now = {
        use openseat_dispatch::Clock;
        w.clock.wall_ms()
    };
    let report = w.runtime.block_on(w.app.deployer.run_once(now));
    assert!(report.errors.is_empty(), "{report:?}");
    let names = || -> Vec<String> {
        w.runtime.block_on(async {
            w.app
                .store
                .list_spaces()
                .await
                .unwrap()
                .into_iter()
                .map(|s| s.name.to_string())
                .collect()
        })
    };
    assert_eq!(names(), ["own", "uploaded"]);
    w.clock.forward(hour * 23);
    let now = {
        use openseat_dispatch::Clock;
        w.clock.wall_ms()
    };
    w.runtime.block_on(w.app.deployer.run_once(now));
    assert_eq!(names(), ["own"]);
}

/// An upload of a bundle of this Hub that sends `first` and then nothing,
/// as a slow or hostile client does.
fn stalled_bundle(w: &World, token: &str, space: &str, first: &[u8]) -> std::net::TcpStream {
    use std::io::Write;
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", w.port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    let head = format!(
        "POST /api/v1/spaces/{space}/bundles HTTP/1.1\r\nHost: localhost\r\n\
         Authorization: Bearer {token}\r\nContent-Length: 60000\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(first).unwrap();
    stream
}

/// The status and body of the answer on a connection.
fn answer_on(mut stream: std::net::TcpStream) -> (u16, serde_json::Value) {
    use std::io::Read;
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status = text
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = text.split_once("\r\n\r\n").map_or("", |(_, body)| body);
    (status, serde_json::from_str(body).unwrap_or_default())
}

/// The uploads of bundles of this Hub in progress, of everyone.
fn bundle_uploads(w: &World) -> usize {
    w.app
        .bundle_uploads
        .count(openseat_types::id::UserId::new())
        .1
}

/// What is left of uploads under the data directory: their temporary
/// trees and files.
fn partial_uploads(w: &World) -> Vec<PathBuf> {
    fn walk(dir: &Path, found: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_name().to_string_lossy().starts_with(".tmp-") {
                found.push(path);
            } else if path.is_dir() {
                walk(&path, found);
            }
        }
    }
    let mut found = Vec::new();
    walk(&w.dir.path().join("data"), &mut found);
    found
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The uploads of bundles of this Hub are bounded as foreign ones are, with
/// places of their own: so many of one user and of everyone, and a pace
/// (the window is shortened to 2 seconds from a minute). A refused or
/// stalled upload leaves nothing behind, and its place is given back.
#[test]
fn bundle_uploads_are_bounded_in_number_and_pace_apart_from_foreign_ones() {
    let w = World::start();
    let limits = w.app.bundle_uploads.limits();
    w.app
        .bundle_uploads
        .set_limits(openseat_hub::api::uploads::UploadLimits {
            per_user: 2,
            total: 3,
            window: Duration::from_secs(2),
            ..limits
        });
    let users: Vec<String> = ["alice", "bob", "carol"]
        .iter()
        .map(|name| {
            let token = w.user(name);
            let reply = w.create(&token, serde_json::json!({ "name": name }));
            assert_eq!(reply.status, 201, "{}", reply.text());
            token
        })
        .collect();
    let (alice, bob, carol) = (&users[0], &users[1], &users[2]);
    let bundle = archive(&[("openseat.toml", "[space]\n")]);
    let send = |token: &str, space: &str| {
        let bearer = format!("Bearer {token}");
        http(
            w.port,
            "POST",
            "localhost",
            &format!("/api/v1/spaces/{space}/bundles"),
            &[("Authorization", bearer.as_str())],
            Some(&bundle),
        )
    };

    let started = Instant::now();
    let mut stalled = vec![
        stalled_bundle(&w, alice, "alice", &bundle[..100]),
        stalled_bundle(&w, alice, "alice", &bundle[..100]),
    ];
    until("alice's uploads reached the Hub", || {
        bundle_uploads(&w) == 2
    });
    let refused = send(alice, "alice");
    assert_eq!(refused.status, 429, "{}", refused.text());
    assert!(refused.text().contains("2 bundles"), "{}", refused.text());
    // A foreign archive has places of its own.
    let held = w.upload(alice, "alice", "test", &script_archive());
    assert_eq!(held.status, 201, "{}", held.text());
    stalled.push(stalled_bundle(&w, bob, "bob", &bundle[..100]));
    until("bob's upload reached the Hub", || bundle_uploads(&w) == 3);
    let refused = send(carol, "carol");
    assert_eq!(refused.status, 429, "{}", refused.text());
    assert!(
        refused.text().contains("most it takes"),
        "{}",
        refused.text()
    );

    // Bytes in the first window, none in the second: `408`.
    for stream in stalled {
        let (status, body) = answer_on(stream);
        assert_eq!(status, 408, "{body}");
        assert_eq!(body["code"], "request.timeout");
    }
    assert!(started.elapsed() < Duration::from_secs(20));
    until("the places were given back", || bundle_uploads(&w) == 0);
    until("the partial uploads were removed", || {
        partial_uploads(&w).is_empty()
    });
    let stored = send(carol, "carol");
    assert!(
        stored.status == 200 || stored.status == 201,
        "{}",
        stored.text()
    );
}

/// A client that sends a byte now and then, never idle for a whole window,
/// is ended all the same when it sends less than the least in a window
/// after the first.
#[test]
fn a_bundle_upload_under_the_least_pace_is_ended() {
    use std::io::Write;
    let w = World::start();
    let limits = w.app.bundle_uploads.limits();
    w.app
        .bundle_uploads
        .set_limits(openseat_hub::api::uploads::UploadLimits {
            window: Duration::from_secs(1),
            min_per_window: 1024,
            ..limits
        });
    let alice = w.user("alice");
    let reply = w.create(&alice, serde_json::json!({ "name": "slow" }));
    assert_eq!(reply.status, 201, "{}", reply.text());
    let bundle = archive(&[("openseat.toml", "[space]\n")]);
    let stream = stalled_bundle(&w, &alice, "slow", &bundle[..10]);
    let mut writer = stream.try_clone().unwrap();
    let bytes = bundle[10..].to_vec();
    let trickle = std::thread::spawn(move || {
        for byte in bytes {
            std::thread::sleep(Duration::from_millis(100));
            if writer.write_all(&[byte]).is_err() {
                return;
            }
        }
    });
    let started = Instant::now();
    let (status, body) = answer_on(stream);
    assert_eq!(status, 408, "{body}");
    assert_eq!(body["code"], "request.timeout");
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "{:?}",
        started.elapsed()
    );
    let _ = trickle.join();
    until("the partial upload was removed", || {
        partial_uploads(&w).is_empty()
    });
}

/// An upload refused before its body is read, of a body far larger than
/// the sockets' buffers, sent whole by a client that reads only after:
/// the client gets the refusal and not a reset, because the Hub closes the
/// connection politely.
#[test]
fn a_client_that_sends_a_large_body_before_it_reads_gets_the_refusal() {
    use std::io::{Read, Write};
    let w = World::start();
    let alice = w.user("alice");
    let reply = w.create(&alice, serde_json::json!({ "name": "large" }));
    assert_eq!(reply.status, 201, "{}", reply.text());
    let size = 32 << 20;
    for path in [
        "/api/v1/spaces/large/bundles",
        "/api/v1/spaces/large/foreign-bundles?format=test",
    ] {
        let mut stream = w.runtime.block_on(async {
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.set_recv_buffer_size(4096).unwrap();
            let stream = socket
                .connect(([127, 0, 0, 1], w.port).into())
                .await
                .unwrap();
            stream.into_std().unwrap()
        });
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {alice}\r\n\
             Content-Length: {size}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).unwrap();
        let chunk = vec![0u8; 1 << 20];
        let mut sent = 0;
        while sent < size {
            if stream.write_all(&chunk).is_err() {
                break;
            }
            sent += chunk.len();
        }
        assert_eq!(sent, size, "{path}: the Hub stopped reading what was sent");
        let mut raw = Vec::new();
        let read = stream.read_to_end(&mut raw);
        let text = String::from_utf8_lossy(&raw);
        assert!(read.is_ok(), "{path}: {read:?} after {text}");
        assert!(text.starts_with("HTTP/1.1 400 "), "{path}: {text}");
        assert!(text.contains("deploy.bundle_rejected"), "{path}: {text}");
    }
}
