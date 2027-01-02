//! Living with images through the API (§5 of the stage 4 plan, piece
//! 4.3-I), on a fake of the `test` kind that declares one image, `py`,
//! whose reference now resolves to the id `c…`. An older id `a…` of the
//! same name is still needed by a stored version. The Hub answers
//! `GET /admin/images` with both ids and their counts, chooses the spaces
//! on the older id for `rebuild --image`, and shows a space whose image
//! its backend no longer holds as `platform_changed` with the detail
//! `image_missing`.
//!
//! Nothing is started and nothing is built: the versions are written to
//! the store as a deployment would leave them. Like every test that
//! builds a Hub, it refuses to run as root.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use openseat_exec::FoundImage;
use openseat_exec::env::Platform;
use openseat_exec::fake::FakeBackend;
use openseat_exec::set::KindBackend;
use openseat_hub::api::{self, Ctx};
use openseat_hub::state::App;
use openseat_hub::{listener, startup};
use openseat_store::conformance;
use openseat_store::repo::{BackendRepo, DeploymentRepo, EnvironmentRepo, ImageRepo, SpaceRepo};
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::api::images::{ImageInfo, ImageState};
use openseat_types::config::{HubConfig, Interpreter, InterpretersConfig};
use openseat_types::id::{SpaceId, UserId, VersionId};
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use tower::ServiceExt;

const PASSWORD: &str = "a password of the test";

fn id(c: char) -> String {
    c.to_string().repeat(64)
}

/// The image the fake declares: `py`, now on `c…`.
fn current() -> FoundImage {
    FoundImage {
        name: "py".into(),
        reference: "localhost/py:1".into(),
        id: Some(id('c')),
        platform: Some(Platform {
            os: "debian".into(),
            os_version: "12".into(),
            arch: "x86_64".into(),
            libc: None,
        }),
        state: ImageState::Usable,
        reason: None,
        interpreters: InterpretersConfig {
            python: vec![Interpreter {
                version: "3.12".into(),
                path: "/usr/bin/python3.12".into(),
            }],
            r: Vec::new(),
            rust: Vec::new(),
            elixir: Vec::new(),
        },
        tools: BTreeMap::new(),
        r_platform: None,
        undecided: false,
        notes: Vec::new(),
        problems: Vec::new(),
        examined: true,
    }
}

/// The configuration: the fake `a` with images, and with `with_b` a
/// second fake `b`, without images, that requires `fs_isolation`.
fn config(dir: &Path, with_b: bool) -> HubConfig {
    let b = if with_b {
        "[[backends]]\nname = \"b\"\nkind = \"test\"\nrequire = [\"fs_isolation\"]\n"
    } else {
        ""
    };
    let text = format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8443\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
         [[backends]]\nname = \"a\"\nkind = \"test\"\ndefault = true\n{b}",
        dir.display()
    );
    HubConfig::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"))
}

/// A password exchanged for a token with the `admin` scope.
async fn admin_token(app: &App, otp: &str) -> String {
    let client: IpAddr = [127, 0, 0, 1].into();
    let mut request = TokenRequest {
        username: "admin".to_owned(),
        password: otp.to_owned(),
        label: "test".to_owned(),
        admin: true,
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

struct Fixture {
    _dir: tempfile::TempDir,
    app: Arc<App>,
    router: axum::Router,
    admin: String,
    user: UserId,
}

impl Fixture {
    async fn start(fake: &FakeBackend) -> Self {
        Self::start_with(fake, None).await
    }

    async fn start_with(fake: &FakeBackend, b: Option<&FakeBackend>) -> Self {
        listener::install_crypto_provider();
        let dir = tempfile::Builder::new()
            .prefix("osh")
            .tempdir_in("/tmp")
            .unwrap();
        let mut given: Vec<(String, Arc<dyn KindBackend>)> =
            vec![("a".to_owned(), Arc::new(fake.clone()))];
        if let Some(b) = b {
            given.push(("b".to_owned(), Arc::new(b.clone())));
        }
        let app = startup::build_with_backends(
            config(dir.path(), b.is_some()),
            None,
            Arc::new(openseat_auth::SystemClock),
            openseat_hub::eval_child::Checker::new(env!("CARGO_BIN_EXE_openseat-hub")),
            Arc::new(openseat_dispatch::SystemClock::new()),
            given,
        )
        .await
        .unwrap();
        startup::recover(&app).await.unwrap();
        let made = app.auth.init_admin("admin", None).await.unwrap();
        let admin = admin_token(&app, &made.password).await;
        Self {
            router: api::router(Arc::clone(&app)),
            user: made.user.id,
            app,
            admin,
            _dir: dir,
        }
    }

    /// A space with one active version on the image id `image` of the
    /// backend `a`, as a deployment on that image leaves it.
    async fn space_on(&self, name: &str, image: &str) -> (SpaceId, VersionId) {
        self.space_at(name, "a", Some(image)).await
    }

    /// A space on `backend` with one active version, on `image` if given.
    async fn space_at(
        &self,
        name: &str,
        backend: &str,
        image: Option<&str>,
    ) -> (SpaceId, VersionId) {
        let store = &self.app.store;
        let space = self
            .app
            .deployer
            .ensure_space(&name.parse().unwrap(), "fastapi", None, None, self.user)
            .await
            .unwrap()
            .0;
        store.record_space_backend(space.id, backend).await.unwrap();
        let space = store.space(space.id).await.unwrap().unwrap();
        let files = conformance::bundle(&space, &format!("sha256:{name}"));
        store.insert_bundle(&files).await.unwrap();
        let version = self.version_of(&space, &files, backend, image).await;
        let mut active = space;
        active.active_version_id = Some(version);
        store.update_space(&active).await.unwrap();
        (active.id, version)
    }

    async fn version_of(
        &self,
        space: &openseat_store::model::Space,
        files: &openseat_store::model::Bundle,
        backend: &str,
        image: Option<&str>,
    ) -> VersionId {
        let _ = space;
        let mut version = conformance::version(files);
        version.backend = Some(backend.to_owned());
        version.image_id = image.map(str::to_owned);
        self.app.store.insert_version(&version).await.unwrap().id
    }

    async fn list(&self) -> Vec<ImageInfo> {
        let (status, list) = self
            .send("GET", openseat_types::api::images::LIST.path, None)
            .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        serde_json::from_value(list).unwrap()
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, serde_json::Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {}", self.admin));
        if body.is_some() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        let body = match body {
            Some(value) => Body::from(value.to_string()),
            None => Body::empty(),
        };
        let mut request = request.body(body).unwrap();
        request.extensions_mut().insert(Ctx {
            request_id: "test-request".to_owned(),
            client: [127, 0, 0, 1].into(),
            https: false,
        });
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| panic!("not JSON: {}", String::from_utf8_lossy(&bytes)));
        (status, value)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_images_their_older_ids_and_the_spaces_on_them() {
    let fake = FakeBackend::new();
    fake.set_images(vec![current()]);
    let fixture = Fixture::start(&fake).await;
    // The Hub recorded the current id at start; the older id is recorded
    // as an earlier start did, under the same name.
    let rows = fixture.app.store.images("a").await.unwrap();
    assert_eq!(
        rows.iter().map(|r| r.image_id.clone()).collect::<Vec<_>>(),
        [id('c')]
    );
    fixture
        .app
        .store
        .record_image(&conformance::images::image("a", &id('a'), "py"))
        .await
        .unwrap();
    fixture.space_on("old", &id('a')).await;
    fixture.space_on("new", &id('c')).await;
    fixture.space_on("newer", &id('c')).await;

    // `admin images`: the current id with its counts, and the older id
    // one stored version still needs.
    let (status, list) = fixture
        .send("GET", openseat_types::api::images::LIST.path, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let list: Vec<ImageInfo> = serde_json::from_value(list).unwrap();
    assert_eq!(list.len(), 1, "{list:?}");
    let py = &list[0];
    assert_eq!(
        (py.name.as_str(), py.reference.as_str()),
        ("py", "localhost/py:1")
    );
    let now = py.current.as_ref().unwrap();
    assert_eq!((now.id.clone(), now.state), (id('c'), ImageState::Usable));
    assert_eq!((now.versions, now.spaces), (0, 2));
    assert_eq!(py.older.len(), 1, "{py:?}");
    assert_eq!(py.older[0].id, id('a'));
    assert_eq!((py.older[0].versions, py.older[0].spaces), (0, 1));

    // The space on the older id is shown as it runs until its backend
    // says the id is gone; then it is `platform_changed`, `image_missing`.
    let (_, before) = fixture.send("GET", "/api/v1/spaces/old", None).await;
    assert_ne!(before["state"], "platform_changed", "{before}");
    fixture.app.backends.note_images("a", &[id('a')], &[]);
    let (status, gone) = fixture.send("GET", "/api/v1/spaces/old", None).await;
    assert_eq!(status, StatusCode::OK, "{gone}");
    assert_eq!(gone["state"], "platform_changed", "{gone}");
    assert_eq!(gone["state_detail"], "image_missing", "{gone}");
    let (_, other) = fixture.send("GET", "/api/v1/spaces/new", None).await;
    assert_ne!(other["state"], "platform_changed", "{other}");
    // Found again, it is no longer missing.
    fixture.app.backends.note_images("a", &[], &[id('a')]);
    let (_, back) = fixture.send("GET", "/api/v1/spaces/old", None).await;
    assert_ne!(back["state"], "platform_changed", "{back}");

    // `rebuild --image py` takes the space on the older id, and no other.
    let create = openseat_types::api::rebuilds::CREATE.path;
    let (status, unknown) = fixture
        .send(
            "POST",
            create,
            Some(serde_json::json!({"image": "nothing"})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{unknown}");
    assert_eq!(unknown["code"], "backend.image_unknown", "{unknown}");
    let (status, both) = fixture
        .send(
            "POST",
            create,
            Some(serde_json::json!({"image": "py", "all": true})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{both}");
    assert_eq!(both["code"], "request.invalid", "{both}");
    let (status, rebuild) = fixture
        .send("POST", create, Some(serde_json::json!({"image": "py"})))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{rebuild}");
    let chosen: Vec<&str> = rebuild["spaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["space"].as_str().unwrap())
        .collect();
    assert_eq!(chosen, ["old"], "{rebuild}");
}

/// [4.3-I, C141(4)] An older id is listed while a version or an
/// environment refers to it, with the spaces whose active version is on
/// it apart from the versions kept; it leaves the list once nothing
/// refers to it. Ids recorded under a name no longer configured are
/// listed under it, marked not configured.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_id_is_listed_while_anything_refers_to_it() {
    let fake = FakeBackend::new();
    fake.set_images(vec![current()]);
    let fixture = Fixture::start(&fake).await;
    let store = &fixture.app.store;
    store
        .record_image(&conformance::images::image("a", &id('a'), "py"))
        .await
        .unwrap();
    store
        .record_image(&conformance::images::image("a", &id('b'), "retired"))
        .await
        .unwrap();
    let (old, on_a) = fixture.space_on("old", &id('a')).await;
    let (_, _) = fixture.space_on("gone", &id('b')).await;
    let older = |list: &[ImageInfo]| -> Vec<(String, u64, u64, u64)> {
        list.iter()
            .find(|i| i.name == "py")
            .unwrap()
            .older
            .iter()
            .map(|o| (o.id.clone(), o.spaces, o.versions, o.environments))
            .collect()
    };
    assert_eq!(older(&fixture.list().await), [(id('a'), 1, 0, 0)]);
    let retired = fixture.list().await;
    let retired = retired.iter().find(|i| i.name == "retired").unwrap();
    assert!(
        !retired.configured && retired.current.is_none(),
        "{retired:?}"
    );
    assert_eq!(retired.older[0].id, id('b'));

    // As after `rebuild --image`: the space runs a new version on the
    // current id; the old version is kept. No space is on the old id.
    let space = store.space(old).await.unwrap().unwrap();
    let files = conformance::bundle(&space, "sha256:old-2");
    store.insert_bundle(&files).await.unwrap();
    let on_c = fixture
        .version_of(&space, &files, "a", Some(&id('c')))
        .await;
    let mut active = space;
    active.active_version_id = Some(on_c);
    store.update_space(&active).await.unwrap();
    assert_eq!(older(&fixture.list().await), [(id('a'), 0, 1, 0)]);
    // An environment alone keeps it listed.
    let mut built = conformance::environment("k-on-a");
    built.image_id = Some(id('a'));
    store.insert_environment(&built).await.unwrap();
    store.delete_version(on_a, 0).await.unwrap();
    assert_eq!(older(&fixture.list().await), [(id('a'), 0, 0, 1)]);
    // Nothing refers to it: it leaves the list.
    store
        .delete_environment(built.id, built.revision)
        .await
        .unwrap();
    assert_eq!(older(&fixture.list().await), []);
}

/// [4.3-I, C141(6)] `rebuild --image` checks the protections of the
/// backends that hold a chosen space only: a backend lacking one it
/// requires does not refuse a rebuild that takes none of its spaces.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rebuild_by_image_checks_only_the_backends_of_its_spaces() {
    let fake = FakeBackend::new();
    fake.set_images(vec![current()]);
    let b = FakeBackend::new();
    b.set_protection(
        openseat_exec::Protection::FsIsolation,
        openseat_exec::Established::missing("not on this fake"),
        openseat_exec::Established::missing("not on this fake"),
    );
    let fixture = Fixture::start_with(&fake, Some(&b)).await;
    fixture
        .app
        .store
        .record_image(&conformance::images::image("a", &id('a'), "py"))
        .await
        .unwrap();
    fixture.space_on("old", &id('a')).await;
    fixture.space_at("on-b", "b", None).await;
    let create = openseat_types::api::rebuilds::CREATE.path;
    // A rebuild of all spaces takes `b`'s, and is refused.
    let (status, all) = fixture
        .send("POST", create, Some(serde_json::json!({"all": true})))
        .await;
    assert_eq!(
        all["code"], "isolation.protection_missing",
        "{status} {all}"
    );
    let (status, rebuild) = fixture
        .send("POST", create, Some(serde_json::json!({"image": "py"})))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{rebuild}");
}
