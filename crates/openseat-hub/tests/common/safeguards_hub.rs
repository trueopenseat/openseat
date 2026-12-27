// A Hub built in process on a given backend, with what the tests of the
// safeguards (stage 4, C50, C67) ask of it. Included by `safeguards.rs`
// and `upgrade_safeguards.rs`, each of which declares the module
// `standin`.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use flate2::Compression;
use flate2::write::GzEncoder;
use http_body_util::BodyExt;
use openseat_exec::env::{ResolveRequest, Resolved};
use openseat_exec::fake::FakeBackend;
use openseat_exec::set::KindBackend;
use openseat_exec::{
    BoxFuture, EnvKind, EnvironmentSpec, Environments, Established, Interpreter, LogSink,
    Protection,
};
use openseat_hub::api::{self, Ctx, ErrorMark};
use openseat_hub::state::App;
use openseat_hub::{listener, startup};
use openseat_store::model;
use openseat_store::repo::{BackendRepo, EventRepo, IntegrationRepo, SpaceRepo};
use openseat_types::api::auth::{PasswordChangeRequired, TokenRequest};
use openseat_types::api::hub_socket::AttachedAs;
use openseat_types::config::HubConfig;
use openseat_types::id::{BuildId, SpaceId, UserId};
use openseat_types::plan::EnvironmentPlan;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

const PASSWORD: &str = "a long password for the test";
const TESTING: &str = openseat_exec::process::TESTING_ONLY_WARNING;
const NOTICE: &str = "This is a test installation; do not enter real credentials.";
const REFUSED: &str = "safeguards.backend_unprotected";

fn now() -> i64 {
    openseat_hub::state::now_ms()
}

/// Runs `work` on a runtime of its own, which is shut down after it: a
/// Hub built there lets go of its data directory, as a stopped process
/// does.
fn phase<T>(work: impl std::future::Future<Output = T>) -> T {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let out = runtime.block_on(work);
    runtime.shutdown_timeout(Duration::from_secs(10));
    out
}

fn temp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("osg")
        .tempdir_in("/tmp")
        .unwrap()
}

/// The backend of a test's Hub.
#[derive(Clone)]
enum On {
    /// The testing-only `process` backend, named `testing`.
    Process,
    /// A fake of the `test` kind named `default`, with this `require`.
    Fake(FakeBackend, &'static str),
    /// No `[[backends]]`: the `systemd` backend of C48, whose probe cannot
    /// run here (no helper).
    Systemd,
}

/// The configuration of a test's Hub: `more` is added at the end.
fn config_text(dir: &Path, on: &On, allow: bool, more: &str) -> String {
    let backend = match on {
        On::Process => {
            "[[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n".to_owned()
        }
        On::Fake(_, require) => {
            format!("[[backends]]\nname = \"default\"\nkind = \"test\"\ndefault = true\n{require}")
        }
        // The member's lock in the test's own directory, not in the
        // machine's `/run/openseat` (C116(3)).
        On::Systemd => format!(
            "[isolation]\nuid_range = [200000, 299999]\n\n[node]\nruntime_dir = \"{}/lock\"\n",
            dir.display()
        ),
    };
    let safeguards = if allow {
        "[safeguards]\nallow_unprotected = true\n"
    } else {
        ""
    };
    format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8443\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\n\
         {backend}\n{safeguards}\n{more}",
        dir.display()
    )
}

/// One Hub, in process.
struct Fixture {
    app: Arc<App>,
    router: axum::Router,
    exporter: opentelemetry_sdk::metrics::InMemoryMetricExporter,
    meters: opentelemetry_sdk::metrics::SdkMeterProvider,
    admin: UserId,
    token: String,
    dir: PathBuf,
}

/// Builds a Hub from `config`, giving the fake its backend.
async fn build(config: HubConfig, on: &On) -> Result<Fixture, String> {
    listener::install_crypto_provider();
    let dir = config.server.data_dir.parent().unwrap().to_path_buf();
    let exporter = opentelemetry_sdk::metrics::InMemoryMetricExporter::default();
    let meters = opentelemetry_sdk::metrics::SdkMeterProvider::builder()
        .with_reader(opentelemetry_sdk::metrics::PeriodicReader::builder(exporter.clone()).build())
        .build();
    let metrics = openseat_telemetry::Metrics::new(
        &opentelemetry::metrics::MeterProvider::meter(&meters, "test"),
        Arc::new(openseat_telemetry::DropCounts::default()),
    );
    let given: Vec<(String, Arc<dyn KindBackend>)> = match on {
        On::Fake(fake, _) => vec![("default".to_owned(), Arc::new(fake.clone()))],
        _ => Vec::new(),
    };
    let app = startup::build_with_backends(
        config,
        Some(metrics),
        Arc::new(openseat_auth::SystemClock),
        openseat_hub::eval_child::Checker::new(env!("CARGO_BIN_EXE_openseat-hub")),
        Arc::new(openseat_dispatch::SystemClock::new()),
        given,
    )
    .await?;
    startup::recover(&app).await.unwrap();
    let (admin, token) = admin_token(&app).await;
    Ok(Fixture {
        router: api::router(Arc::clone(&app)),
        app,
        exporter,
        meters,
        admin,
        token,
        dir,
    })
}

async fn start(dir: &Path, on: &On, allow: bool, more: &str) -> Result<Fixture, String> {
    let text = config_text(dir, on, allow, more);
    let config = HubConfig::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
    build(config, on).await
}

/// The administrator, signed in, with a token of every scope. Made once
/// per data directory.
async fn admin_token(app: &App) -> (UserId, String) {
    let client: IpAddr = [127, 0, 0, 1].into();
    let mut request = TokenRequest {
        username: "admin".to_owned(),
        password: PASSWORD.to_owned(),
        label: "test".to_owned(),
        admin: true,
        provider: None,
    };
    if app.auth.exchange_password(&request, client).await.is_err() {
        let otp = app.auth.init_admin("admin", None).await.unwrap();
        request.password = otp.password;
        let refused = app
            .auth
            .exchange_password(&request, client)
            .await
            .unwrap_err();
        let change: PasswordChangeRequired =
            serde_json::from_value(refused.detail.unwrap()).unwrap();
        app.auth
            .change_password_with_token(&change.change_token, PASSWORD, Some(client))
            .await
            .unwrap();
        request.password = PASSWORD.to_owned();
    }
    let token = app
        .auth
        .exchange_password(&request, client)
        .await
        .unwrap()
        .token;
    let user = app
        .auth
        .authenticate_bearer(&token, Some(client))
        .await
        .unwrap()
        .user
        .id;
    (user, token)
}

impl Fixture {
    async fn stop(self) {
        self.app.dispatcher.shutdown();
        self.app.events.flush().await;
        self.app.store.close().await;
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        cookie: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> Answer {
        self.send_with(method, path, cookie, body, &[]).await
    }

    async fn send_with(
        &self,
        method: &str,
        path: &str,
        cookie: Option<&str>,
        body: Option<serde_json::Value>,
        headers: &[(&str, String)],
    ) -> Answer {
        let mut request = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            request = request.header(*name, value.as_str());
        }
        match cookie {
            Some(cookie) => request = request.header(header::COOKIE, cookie),
            None => {
                request = request.header(header::AUTHORIZATION, format!("Bearer {}", self.token));
            }
        }
        let body = match body {
            Some(body) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let mut request = request.body(body).unwrap();
        request.extensions_mut().insert(Ctx {
            request_id: "test-request".to_owned(),
            client: [127, 0, 0, 1].into(),
            https: false,
        });
        let response = self.router.clone().oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        Answer {
            status: parts.status,
            error: parts
                .extensions
                .get::<ErrorMark>()
                .map(|mark| mark.0.code.as_str().to_owned()),
            location: parts
                .headers
                .get(header::LOCATION)
                .map(|v| v.to_str().unwrap().to_owned()),
            cookies: parts
                .headers
                .get_all(header::SET_COOKIE)
                .iter()
                .map(|v| v.to_str().unwrap().split(';').next().unwrap().to_owned())
                .collect(),
            body: String::from_utf8_lossy(&body.collect().await.unwrap().to_bytes()).into_owned(),
        }
    }

    async fn api(&self, method: &str, path: &str, body: Option<serde_json::Value>) -> Answer {
        self.send(method, path, None, body).await
    }

    /// Waits until the store holds `count` space secrets: a change to them
    /// is applied after the API has answered.
    async fn secrets_become(&self, count: usize) {
        for _ in 0..200 {
            if self.app.store.list_all_secrets().await.unwrap().len() == count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the store does not hold {count} secrets");
    }

    /// The `Cookie` header of a new browser session of the administrator.
    async fn session(&self) -> String {
        let signed_in = self
            .app
            .auth
            .sign_in("admin", PASSWORD, [127, 0, 0, 1].into())
            .await
            .unwrap();
        let name = self
            .app
            .auth
            .cookies()
            .name(openseat_auth::session::CookieKind::Session, false)
            .unwrap();
        format!("{name}={}", signed_in.value)
    }

    /// A space of the administrator's, made through the API.
    async fn space(&self, name: &str) -> model::Space {
        self.space_of(name, "script-python").await
    }

    /// A space of `content_type`, made through the API.
    async fn space_of(&self, name: &str, content_type: &str) -> model::Space {
        let made = self
            .api(
                "POST",
                "/api/v1/spaces",
                Some(serde_json::json!({ "name": name, "type": content_type })),
            )
            .await;
        assert!(made.status.is_success(), "{}", made.body);
        self.app.store.space_by_name(name).await.unwrap().unwrap()
    }

    /// Binds a Hub socket in process for a unit of `space`'s active
    /// version, with `integration` attached `attached_as` and the space's
    /// state approved.
    async fn socket(
        &self,
        space: &model::Space,
        integration: Option<&model::Integration>,
        attached_as: AttachedAs,
    ) -> PathBuf {
        let space = with_a_version(&self.app, space.clone()).await;
        if let Some(integration) = integration {
            self.app
                .store
                .put_attachment(&model::Attachment {
                    space_id: space.id,
                    integration_id: integration.id,
                    attached_as,
                    attached_by: self.admin,
                    attached_at: now(),
                }, space.owner)
                .await
                .unwrap();
        }
        let approved = openseat_deploy::approval::everything(&space, self.admin, now());
        self.app
            .store
            .set_approved(space.id, &approved, now())
            .await
            .unwrap();
        self.bind_unit(&space).await
    }

    /// Binds a Hub socket in process for a unit of `space`'s active
    /// version, made from its state now.
    async fn bind_unit(&self, space: &model::Space) -> PathBuf {
        let space = self.app.store.space(space.id).await.unwrap().unwrap();
        let version = space.active_version_id.unwrap();
        let state = openseat_deploy::approval::unit_digest(&space, version);
        let dir = self.dir.join(format!("unit-{}", space.name));
        std::fs::create_dir_all(&dir).unwrap();
        let place = openseat_exec::HubSocketPlace::Local {
            peer_uid: std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&dir).unwrap()),
            dir,
        };
        self.app
            .hub_sockets
            .bind(
                &place,
                &openseat_types::id::InstanceId::new(),
                space.id,
                version,
                Some(state),
            )
            .unwrap()
    }

    /// The value of the gauge `openseat.backend.unprotected` for `backend`.
    fn gauge(&self, backend: &str) -> Option<i64> {
        use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
        self.meters.force_flush().unwrap();
        let mut value = None;
        for resource in self.exporter.get_finished_metrics().unwrap() {
            for scope in resource.scope_metrics() {
                for metric in scope.metrics() {
                    if metric.name() != "openseat.backend.unprotected" {
                        continue;
                    }
                    let AggregatedMetrics::I64(MetricData::Gauge(gauge)) = metric.data() else {
                        panic!("not a gauge of integers");
                    };
                    for point in gauge.data_points() {
                        if point
                            .attributes()
                            .any(|kv| kv.key.as_str() == "backend" && kv.value.as_str() == backend)
                        {
                            value = Some(point.value());
                        }
                    }
                }
            }
        }
        value
    }

    /// The count of token requests on Hub sockets of `space` for
    /// `integration` (`unknown` when it was not found) with `result`.
    fn token_requests(&self, space: &str, integration: &str, result: &str) -> u64 {
        use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
        self.meters.force_flush().unwrap();
        let mut count = 0;
        for resource in self.exporter.get_finished_metrics().unwrap() {
            for scope in resource.scope_metrics() {
                for metric in scope.metrics() {
                    if metric.name() != "openseat.integration.token_requests" {
                        continue;
                    }
                    let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
                        panic!("not a counter");
                    };
                    for point in sum.data_points() {
                        let has = |key: &str, value: &str| {
                            point
                                .attributes()
                                .any(|kv| kv.key.as_str() == key && kv.value.as_str() == value)
                        };
                        if has("openseat.space", space)
                            && has("openseat.integration", integration)
                            && has("result", result)
                        {
                            count = count.max(point.value());
                        }
                    }
                }
            }
        }
        count
    }

    /// Waits until the backend `default` was asked to establish its
    /// protections `count` times in all.
    async fn establishes_become(&self, fake: &FakeBackend, count: usize) {
        for _ in 0..900 {
            if establishes(fake) >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the backend was not asked to establish {count} times");
    }

    /// The events of `kind`, oldest first.
    async fn events(&self, kind: &str) -> Vec<openseat_types::event::Event> {
        self.app.events.flush().await;
        let mut events: Vec<_> = self
            .app
            .store
            .list_events(None, None, 500)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == kind)
            .collect();
        events.reverse();
        events
    }
}

/// How many times `fake` was asked to establish its protections.
fn establishes(fake: &FakeBackend) -> usize {
    fake.calls()
        .iter()
        .filter(|call| matches!(call, openseat_exec::fake::Call::Establish))
        .count()
}

struct Answer {
    status: StatusCode,
    error: Option<String>,
    location: Option<String>,
    cookies: Vec<String>,
    body: String,
}

impl Answer {
    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or_else(|_| panic!("not JSON: {}", self.body))
    }

    /// Asserts C67's refusal, naming `backend`.
    fn refused(&self, backend: &str, what: &str) {
        assert_eq!(self.status, StatusCode::CONFLICT, "{what}: {}", self.body);
        assert_eq!(
            self.error.as_deref(),
            Some(REFUSED),
            "{what}: {}",
            self.body
        );
        assert!(
            self.body.contains(&format!(
                "content on backend `{backend}` runs as the Hub's user"
            )),
            "{what}: {}",
            self.body
        );
    }
}

/// `space` with version 1 stored and made its active version.
async fn with_a_version(app: &App, space: model::Space) -> model::Space {
    use openseat_store::repo::DeploymentRepo;
    let bundle = model::Bundle {
        id: openseat_types::id::BundleId::new(),
        created_at: now(),
        space_id: space.id,
        content_hash: "sha256:aaaa".to_owned(),
        size: 1,
        file_count: 1,
    };
    app.store.insert_bundle(&bundle).await.unwrap();
    let plan: openseat_types::plan::VersionPlan = serde_json::from_value(serde_json::json!({
        "kind": "job",
        "plan_version": 1,
        "environment": null,
        "run": {
            "command": ["{tool:quarto}/quarto", "render", "--output-dir", "{output}"],
            "env": {},
            "workdir": "copy",
            "loopback": false
        },
        "outputs": { "index": "index.html" },
        "run_on_deploy": true
    }))
    .unwrap();
    let version = app
        .store
        .insert_version(&model::Version {
            id: openseat_types::id::VersionId::new(),
            created_at: now(),
            space_id: space.id,
            bundle_id: bundle.id,
            number: 1,
            plan,
            plan_version: openseat_types::plan::PLAN_VERSION,
            definition_version: String::new(),
            environment_id: None,
            interpreter_version: None,
            interpreter_path: None,
            backend: None,
            settings: Default::default(),
            params: Default::default(),
            image_id: None,
            not_understood: None,
        })
        .await
        .unwrap();
    // Read again: a change to its secrets moves its revision.
    let mut active = app.store.space(space.id).await.unwrap().unwrap();
    active.active_version_id = Some(version.id);
    app.store.update_space(&active).await.unwrap()
}

/// One request on a Hub socket: the status and the JSON body.
async fn on_socket(socket: &Path, path: &str, body: &str) -> (u16, serde_json::Value) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: hub\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.unwrap();
    let text = String::from_utf8_lossy(&answer).into_owned();
    let status = text
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = text.split_once("\r\n\r\n").map_or("", |(_, b)| b);
    (status, serde_json::from_str(body).unwrap_or_default())
}

fn code_of(body: &serde_json::Value) -> String {
    body["error"]["code"]
        .as_str()
        .or_else(|| body["code"].as_str())
        .unwrap_or_default()
        .to_owned()
}

/// An integration of the `oauth2` template at the stand-in, as the API
/// takes it.
fn o2_body(si: &standin::StandIn, name: &str, kind: &str) -> serde_json::Value {
    let base = si.base();
    serde_json::json!({
        "name": name,
        "template": "oauth2",
        "kind": kind,
        "authorize_url": format!("{base}/o2/authorize"),
        "token_url": format!("{base}/o2/token"),
        "userinfo_url": format!("{base}/o2/userinfo"),
        "revoke_url": format!("{base}/o2/revoke"),
        "client_id": "o2-client",
        "client_secret": standin::CLIENT_SECRET,
        "scopes": ["files"],
    })
}

/// Connects the administrator to `integration` as the library does, and
/// returns the stored connection.
async fn connect(
    f: &Fixture,
    si: &standin::StandIn,
    integration: &model::Integration,
) -> model::Connection {
    let i = &f.app.integrations;
    let (url, flow) = i.start(integration, "s1", now()).unwrap();
    let back = si.authorize(&url);
    let query = back.split_once('?').unwrap().1;
    let pairs: std::collections::BTreeMap<String, String> = query
        .split('&')
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| (k.to_owned(), standin::decode(v)))
        .collect();
    let (reference, _) = i
        .callback(
            integration,
            Some(&flow),
            "s1",
            f.admin,
            Some(&pairs["code"]),
            Some(&pairs["state"]),
            now(),
        )
        .await
        .unwrap();
    i.confirm(&reference, f.admin, "s1", integration, now())
        .await
        .unwrap()
}

async fn integration(f: &Fixture, name: &str) -> model::Integration {
    f.app
        .store
        .integration_by_name(name)
        .await
        .unwrap()
        .unwrap()
}

/// A fake declaring what the `process` backend declares.
fn like_process() -> FakeBackend {
    let fake = FakeBackend::new();
    fake.update_capabilities(|caps| {
        for report in &mut caps.protections {
            report.instances = Established::missing("as on `process`");
            report.builds = Established::missing("as on `process`");
        }
        caps.warning = Some(format!("{TESTING}. As on `process`."));
        caps.testing_only = true;
    });
    fake
}

/// A fake whose `distinct_identity` is still pending, as a host's before
/// its probe has run. It is required, so the Hub probes it again.
fn pending() -> FakeBackend {
    let fake = FakeBackend::new();
    fake.set_protection(
        Protection::DistinctIdentity,
        Established::pending("not probed yet"),
        Established::pending("not probed yet"),
    );
    fake
}
