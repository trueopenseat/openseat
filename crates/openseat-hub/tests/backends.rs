//! The Hub on a set of backends (stage 4), with two fakes of the `test`
//! kind given to `startup::build_with_backends`: `a`, the default, and
//! `b`. Everything of a space is done on the backend the store records
//! for it, and nowhere else; on a backend that is stopped or not
//! configured it is refused with that backend's own code, and no backend
//! is reached.

use flate2::Compression;
use flate2::write::GzEncoder;
use openseat_dispatch::Request;
use openseat_exec::env::{ResolveRequest, Resolved};
use openseat_exec::fake::{Call, FakeBackend, RunBehaviour};
use openseat_exec::set::KindBackend;
use openseat_exec::{
    BoxFuture, EnvKind, EnvironmentSpec, Environments, Established, Interpreter, LogSink,
    Protection,
};
use openseat_hub::state::App;
use openseat_hub::{listener, startup};
use openseat_store::model::{Environment, EnvironmentKind, EnvironmentState, Space};
use openseat_store::repo::{BackendRepo, EnvironmentRepo, EventRepo, SpaceRepo, UserRepo};
use openseat_types::api::runs::RunState;
use openseat_types::config::HubConfig;
use openseat_types::error::{ErrorCode, Result};
use openseat_types::id::{BuildId, EnvironmentId, SpaceId, UserId};
use openseat_types::plan::EnvironmentPlan;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Plans every environment at once, with a key of the backend's own, so
/// that the two fakes' environments never share a key.
struct Planner {
    tag: &'static str,
}

impl Environments for Planner {
    fn plan(
        &self,
        _plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
    ) -> Result<EnvironmentSpec> {
        let lockfile = bundle_dir.join("uv.lock");
        let mut hasher = DefaultHasher::new();
        self.tag.hash(&mut hasher);
        std::fs::read(&lockfile)
            .unwrap_or_default()
            .hash(&mut hasher);
        let part = format!("{:016x}", hasher.finish());
        Ok(EnvironmentSpec {
            key: part.repeat(4),
            kind: EnvKind::PythonUvLock,
            lockfile,
            interpreter: Interpreter {
                version: "3.13".to_owned(),
                path: "/usr/bin/python3".into(),
            },
            build_id: BuildId::new(),
            space_id: space,
            private_space_id: None,
            steps: Vec::new(),
            bundle: None,
            image: None,
            before_replacing: None,
            taking_up: None,
            rust: None,
            prebuilt: None,
        })
    }

    fn platform_changed(&self, _key: &str) -> Option<bool> {
        Some(false)
    }

    fn plan_with_steps(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
        steps: &[openseat_types::plan::PlanStep],
        bundle: &str,
    ) -> openseat_types::error::Result<EnvironmentSpec> {
        openseat_exec::backend::plan_then_steps(self, plan, bundle_dir, space, steps, bundle)
    }

    fn plan_on_image(
        &self,
        _plan: &EnvironmentPlan,
        _bundle_dir: &Path,
        _space: SpaceId,
        _steps: &[openseat_types::plan::PlanStep],
        _bundle: &str,
        _image: &openseat_exec::ImageUse,
    ) -> openseat_types::error::Result<EnvironmentSpec> {
        Err(openseat_exec::backend::no_images())
    }

    // It builds nothing, so nothing is cut off or removed.
    fn remove(
        &self,
        _key: &str,
        still_unused: Option<openseat_exec::ReplaceCheck>,
    ) -> BoxFuture<'_, openseat_types::error::Result<()>> {
        Box::pin(async move {
            match still_unused {
                Some(check) => check.run().await,
                None => Ok(()),
            }
        })
    }

    fn heal(&self, _key: &str) -> BoxFuture<'_, openseat_types::error::Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn resolve(&self, _request: ResolveRequest, _log: LogSink) -> BoxFuture<'_, Result<Resolved>> {
        Box::pin(async { unreachable!("nothing is resolved here") })
    }

    fn discard_resolution(&self, _id: BuildId) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

/// The two fakes, which outlive a Hub as a host's backends do.
struct Fakes {
    a: FakeBackend,
    b: FakeBackend,
}

impl Fakes {
    fn new() -> Self {
        let fakes = Self {
            a: FakeBackend::new(),
            b: FakeBackend::new(),
        };
        fakes.a.set_environments(Arc::new(Planner { tag: "a" }));
        fakes.b.set_environments(Arc::new(Planner { tag: "b" }));
        fakes
    }

    fn clear(&self) {
        self.a.clear_calls();
        self.b.clear_calls();
    }

    /// Asserts that neither fake was asked anything since the last
    /// `clear`.
    fn untouched(&self, what: &str) {
        assert!(self.a.calls().is_empty(), "{what}: a: {:?}", self.a.calls());
        assert!(self.b.calls().is_empty(), "{what}: b: {:?}", self.b.calls());
    }
}

fn config(dir: &Path, with_b: bool, b_more: &str) -> HubConfig {
    let b = if with_b {
        format!("[[backends]]\nname = \"b\"\nkind = \"test\"\n{b_more}")
    } else {
        String::new()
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

/// One Hub process, on a runtime of its own so that stopping it lets go
/// of everything it holds.
struct Hub {
    runtime: tokio::runtime::Runtime,
    app: Arc<App>,
    user: UserId,
    /// The administrator's one-time password, when this Hub made it.
    otp: Option<String>,
}

impl Hub {
    fn start(dir: &Path, fakes: &Fakes, with_b: bool, b_more: &str) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let hub = Self::build(runtime, fakes, config(dir, with_b, b_more), with_b);
        hub.unwrap_or_else(|e| panic!("{e}"))
    }

    /// A Hub of `config`, or why its start is refused.
    fn build(
        runtime: tokio::runtime::Runtime,
        fakes: &Fakes,
        config: HubConfig,
        with_b: bool,
    ) -> std::result::Result<Self, String> {
        let mut given: Vec<(String, Arc<dyn KindBackend>)> =
            vec![("a".to_owned(), Arc::new(fakes.a.clone()))];
        if with_b {
            given.push(("b".to_owned(), Arc::new(fakes.b.clone())));
        }
        Self::build_given(runtime, config, given)
    }

    fn build_given(
        runtime: tokio::runtime::Runtime,
        config: HubConfig,
        given: Vec<(String, Arc<dyn KindBackend>)>,
    ) -> std::result::Result<Self, String> {
        listener::install_crypto_provider();
        let built = runtime.block_on(async {
            let app = startup::build_with_backends(
                config,
                None,
                Arc::new(openseat_auth::SystemClock),
                openseat_hub::eval_child::Checker::new(env!("CARGO_BIN_EXE_openseat-hub")),
                Arc::new(openseat_dispatch::SystemClock::new()),
                given,
            )
            .await?;
            startup::recover(&app).await.unwrap();
            let (user, otp) = match app.store.user_by_name("admin").await.unwrap() {
                Some(user) => (user.id, None),
                None => {
                    let made = app.auth.init_admin("admin", None).await.unwrap();
                    (made.user.id, Some(made.password))
                }
            };
            Ok::<_, String>((app, user, otp))
        });
        let (app, user, otp) = built?;
        Ok(Self {
            runtime,
            app,
            user,
            otp,
        })
    }

    fn stop(self) {
        let Hub { runtime, app, .. } = self;
        runtime.block_on(async {
            app.dispatcher.shutdown();
            app.events.flush().await;
            app.store.close().await;
        });
        drop(runtime);
        drop(app);
    }

    fn on<T>(&self, work: impl Future<Output = T>) -> T {
        self.runtime.block_on(work)
    }

    /// A new space of `content_type`, recorded on `backend` when given.
    fn space(&self, name: &str, content_type: &str, backend: Option<&str>) -> Space {
        self.on(async {
            let space = self
                .app
                .deployer
                .ensure_space(&name.parse().unwrap(), content_type, None, None, self.user)
                .await
                .unwrap()
                .0;
            if let Some(backend) = backend {
                self.app
                    .store
                    .record_space_backend(space.id, backend)
                    .await
                    .unwrap();
            }
            self.app.store.space(space.id).await.unwrap().unwrap()
        })
    }

    /// Deploys the files and says how it ended: `Ok` or the error's code
    /// and message.
    fn deploy(
        &self,
        space: SpaceId,
        files: &[(&str, &str)],
    ) -> std::result::Result<(), (ErrorCode, String)> {
        self.on(async {
            let bundle = self
                .app
                .deployer
                .bundles()
                .store_archive(space, &archive(files), self.app.now())
                .await
                .unwrap()
                .bundle
                .id;
            let begun = self
                .app
                .deployer
                .create_deployment(space, bundle, self.user, false)
                .await
                .map_err(|e| (e.code, e.message))?;
            let ended = self.app.deployer.wait_deployment(begun.id).await.unwrap();
            match self.app.deployer.deployment_error(&ended) {
                None => Ok(()),
                Some(error) => Err((error.code, error.message)),
            }
        })
    }

    /// Waits, in real time, until `done`.
    fn until(&self, what: &str, mut done: impl FnMut(&Hub) -> bool) {
        for _ in 0..2000 {
            if done(self) {
                return;
            }
            self.on(async {
                self.app.dispatcher.poke_all();
                tokio::time::sleep(Duration::from_millis(5)).await;
            });
        }
        panic!("{what} did not happen");
    }
}

/// Writes `b`'s state `stopped`, as an administrator's stop does.
async fn stop_b(hub: &Hub) -> Result<()> {
    hub.app
        .store
        .set_backend_state(
            "b",
            openseat_types::api::backends::BackendState::Stopped,
            None,
            1,
        )
        .await
        .map(|_| ())
        .map_err(Into::into)
}

fn archive(files: &[(&str, &str)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (path, text) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, path, text.as_bytes())
            .unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

fn project(name: &str, content_type: &str) -> String {
    format!("schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"{content_type}\"\n")
}

const UV_LOCK: &str = "version = 1\nrequires-python = \">=3.11\"\n\n[[package]]\nname = \"fastapi\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"uvicorn\"\nversion = \"0.1.0\"\n";

fn script(project: &str) -> Vec<(&str, &str)> {
    vec![("openseat.toml", project), ("main.sh", "echo hello\n")]
}

fn service<'a>(project: &'a str, lock: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("openseat.toml", project),
        ("main.py", "app = None\n"),
        ("uv.lock", lock),
    ]
}

fn has(fake: &FakeBackend, call: impl Fn(&Call) -> bool) -> bool {
    fake.calls().iter().any(call)
}

fn temp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("osb")
        .tempdir_in("/tmp")
        .unwrap()
}

/// [4.1-B] With two `test` fakes `a` (default) and `b`, `b` lacking a
/// protection it requires: deployments to `a` succeed and to `b` fail with
/// `isolation.protection_missing` naming `b`. The default backend's
/// protections refuse nothing on the other, and the other's lack refuses
/// nothing on the default.
#[test]
fn a_backend_lacking_a_protection_it_requires_refuses_its_own_spaces_only() {
    let dir = temp();
    let fakes = Fakes::new();
    fakes.b.set_protection(
        Protection::FsIsolation,
        Established::missing("not on this fake"),
        Established::missing("not on this fake"),
    );
    let hub = Hub::start(dir.path(), &fakes, true, "require = [\"fs_isolation\"]\n");
    let on_a = hub.space("on-a", "script-bash", None);
    let on_b = hub.space("on-b", "script-bash", Some("b"));
    hub.deploy(on_a.id, &script(&project("on-a", "script-bash")))
        .unwrap();
    let (code, message) = hub
        .deploy(on_b.id, &script(&project("on-b", "script-bash")))
        .unwrap_err();
    assert_eq!(code, ErrorCode::IsolationProtectionMissing, "{message}");
    assert!(message.contains("`b`"), "{message}");
    // The API's own check names the backend too.
    let (name, missing) = hub
        .app
        .missing_protections(&on_b, &openseat_hub::state::DEPLOYMENT_WORK)
        .unwrap();
    assert_eq!(
        (name.as_str(), missing),
        ("b", vec![openseat_types::config::Protection::FsIsolation])
    );
    let (name, missing) = hub
        .app
        .missing_protections(&on_a, &openseat_hub::state::DEPLOYMENT_WORK)
        .unwrap();
    assert_eq!((name.as_str(), missing), ("a", Vec::new()));
    // Nothing of `b`'s space was prepared anywhere.
    assert!(!has(&fakes.b, |c| matches!(c, Call::PrepareSpace { .. })));
    assert!(!has(
        &fakes.a,
        |c| matches!(c, Call::PrepareSpace { space } if *space == on_b.id)
    ));
    hub.stop();
}

/// [4.1-B] After a Hub restart, a run of a space on `b` is stopped and
/// removed on `b`, and `a` is asked nothing about it.
#[test]
fn after_a_restart_a_run_on_b_is_stopped_and_removed_on_b() {
    let dir = temp();
    let fakes = Fakes::new();
    let hub = Hub::start(dir.path(), &fakes, true, "");
    let space = hub.space("job", "script-bash", Some("b"));
    hub.deploy(space.id, &script(&project("job", "script-bash")))
        .unwrap();
    fakes.b.set_run_behaviour(RunBehaviour::Hangs);
    let run = hub
        .on(hub.app.deployer.request_run(space.id, Some(hub.user)))
        .unwrap();
    hub.until("the run to start on b", |_| {
        fakes.b.running_runs().contains(&run.id)
    });
    assert!(!has(&fakes.a, |c| matches!(c, Call::StartRun { .. })));
    let user = hub.user;
    hub.stop();

    // The next Hub knows the run's backend from the store alone.
    fakes.clear();
    let hub = Hub::start(dir.path(), &fakes, true, "");
    hub.on(hub.app.deployer.cancel_run(run.id, Some(user)))
        .unwrap();
    hub.until("the run to be removed on b", |_| {
        has(
            &fakes.b,
            |c| matches!(c, Call::RemoveRun { run: r } if *r == run.id),
        )
    });
    assert!(has(
        &fakes.b,
        |c| matches!(c, Call::StopRun { run: r } if *r == run.id)
    ));
    for call in fakes.a.calls() {
        assert!(
            !matches!(
                call,
                Call::StopRun { .. } | Call::FinishRun { .. } | Call::RemoveRun { .. }
            ),
            "{call:?}"
        );
    }
    hub.stop();
}

/// [4.1-B] Retention removes an environment on the backend recorded for
/// it, and none on the other; one recorded on none is removed nowhere
/// (C53), and its row is kept, so that its directory is not forgotten.
#[test]
fn retention_removes_an_environment_on_its_own_backend_only() {
    let dir = temp();
    let fakes = Fakes::new();
    let hub = Hub::start(dir.path(), &fakes, true, "");
    let unused = |key: &str, backend: Option<&str>| Environment {
        id: EnvironmentId::new(),
        created_at: 0,
        updated_at: 0,
        revision: 1,
        key: key.repeat(64),
        kind: EnvironmentKind::PythonUv,
        private_space_id: None,
        state: EnvironmentState::Ready,
        size: None,
        last_used_at: 0,
        backend: backend.map(str::to_owned),
        image_id: None,
    };
    let on_a = unused("a", Some("a"));
    let on_b = unused("b", Some("b"));
    let on_none = unused("c", None);
    hub.on(async {
        for environment in [&on_a, &on_b, &on_none] {
            hub.app.store.insert_environment(environment).await.unwrap();
        }
    });
    fakes.clear();
    hub.on(hub.app.deployer.run_once(hub.app.now()));
    let removed = |fake: &FakeBackend| -> Vec<String> {
        fake.calls()
            .into_iter()
            .filter_map(|c| match c {
                Call::RemoveEnvironment { key } => Some(key),
                _ => None,
            })
            .collect()
    };
    assert_eq!(removed(&fakes.a), vec![on_a.key.clone()]);
    assert_eq!(removed(&fakes.b), vec![on_b.key.clone()]);
    hub.on(async {
        for environment in [&on_a, &on_b] {
            assert!(
                hub.app
                    .store
                    .environment(environment.id)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        // Its directory could not be removed: the row stays, and says
        // where the directory is once a backend is recorded for it.
        let kept = hub.app.store.environment(on_none.id).await.unwrap();
        assert_eq!(kept.map(|e| e.key), Some(on_none.key.clone()));
    });
    hub.stop();
}

/// [4.0-C] C124(4): an environment that has no backend recorded after
/// the first start (a row of before the upgrade that was stored late) is
/// given the default at the next start, so that what is asked of its
/// backend is answered, and a build in place of it is checked.
#[test]
fn an_environment_with_no_backend_is_given_the_default_at_start() {
    let dir = temp();
    let fakes = Fakes::new();
    let hub = Hub::start(dir.path(), &fakes, true, "");
    let lost = Environment {
        id: EnvironmentId::new(),
        created_at: 0,
        updated_at: 0,
        revision: 1,
        key: "d".repeat(64),
        kind: EnvironmentKind::PythonUv,
        private_space_id: None,
        state: EnvironmentState::Ready,
        size: None,
        last_used_at: hub.app.now(),
        backend: None,
        image_id: None,
    };
    hub.on(hub.app.store.insert_environment(&lost)).unwrap();
    assert_eq!(
        hub.on(hub.app.store.environment_backend(&lost.key))
            .unwrap(),
        None
    );
    hub.stop();

    let hub = Hub::start(dir.path(), &fakes, true, "");
    assert_eq!(
        hub.on(hub.app.store.environment_backend(&lost.key))
            .unwrap(),
        Some("a".to_owned())
    );
    // C129(4): not silently; the event says how many, and to which.
    let given: Vec<serde_json::Value> = hub
        .on(hub.app.store.list_events(None, None, 500))
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "backend.assigned" && e.detail.get("environments").is_some())
        .map(|e| e.detail)
        .collect();
    assert_eq!(
        given,
        [serde_json::json!({"backend": "a", "environments": 1})]
    );
    hub.stop();

    // Given once: the next start finds none without one.
    let hub = Hub::start(dir.path(), &fakes, true, "");
    let given = hub
        .on(hub.app.store.list_events(None, None, 500))
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "backend.assigned" && e.detail.get("environments").is_some())
        .count();
    assert_eq!(given, 1);
    hub.stop();
}

/// [4.1-B] A deployment past its plan phase on `b`, with `b` stopped,
/// fails with `503` `backend.stopped` and starts nothing; the space on `a`
/// deploys as before.
#[test]
fn a_deployment_on_a_stopped_backend_fails_with_its_code_and_starts_nothing() {
    let dir = temp();
    let fakes = Fakes::new();
    let hub = Hub::start(dir.path(), &fakes, true, "");
    let on_b = hub.space("on-b", "script-bash", Some("b"));
    let on_a = hub.space("on-a", "script-bash", None);
    hub.on(hub.app.backends.change_state("b", stop_b(&hub)))
        .unwrap();
    fakes.clear();
    let (code, message) = hub
        .deploy(on_b.id, &script(&project("on-b", "script-bash")))
        .unwrap_err();
    assert_eq!(code, ErrorCode::BackendStopped, "{message}");
    assert_eq!(code.http_status(), Some(503));
    assert!(message.contains("`b`"), "{message}");
    fakes.untouched("a deployment on a stopped backend");
    hub.deploy(on_a.id, &script(&project("on-a", "script-bash")))
        .unwrap();
    assert!(fakes.b.calls().is_empty(), "{:?}", fakes.b.calls());
    hub.stop();
}

/// The guard: every path of the Hub reaches only the backend recorded for
/// the space. With that backend stopped, and then not configured, each
/// path refuses with that backend's own code and no backend is reached:
/// nothing falls through to the default.
#[test]
fn nothing_of_a_space_falls_through_to_another_backend() {
    let dir = temp();
    let fakes = Fakes::new();
    let hub = Hub::start(dir.path(), &fakes, true, "");
    // What every start asks of every backend: establish, list.
    fakes.clear();
    let service_b = hub.space("svc", "fastapi", Some("b"));
    let job_b = hub.space("job", "script-bash", Some("b"));
    hub.deploy(service_b.id, &service(&project("svc", "fastapi"), UV_LOCK))
        .unwrap();
    hub.deploy(job_b.id, &script(&project("job", "script-bash")))
        .unwrap();
    // Open: everything of these spaces is on `b`.
    assert!(has(&fakes.b, |c| matches!(c, Call::Prepare { .. })));
    assert!(has(&fakes.b, |c| matches!(c, Call::Start { .. })));
    let run = hub
        .on(hub.app.deployer.request_run(job_b.id, Some(hub.user)))
        .unwrap();
    hub.until("the run to end", |hub| {
        hub.on(hub.app.deployer.run(run.id))
            .unwrap()
            .state
            .is_terminal()
    });
    assert!(has(
        &fakes.b,
        |c| matches!(c, Call::StartRun { run: r } if *r == run.id)
    ));
    // The run's end is stored before its traces are removed (C128(5)):
    // the removal on `b` comes after the row says it ended. It is work of
    // the open backend, and the last the run's task does; the backend is
    // stopped and its calls cleared only after it, or it would count as a
    // call that reached a stopped backend.
    hub.until("the run's traces to be removed", |_| {
        has(
            &fakes.b,
            |c| matches!(c, Call::RemoveRun { run: r } if *r == run.id),
        )
    });
    assert!(
        fakes.a.calls().is_empty(),
        "nothing reached the default: {:?}",
        fakes.a.calls()
    );

    // Stopped: every path refuses with `backend.stopped`.
    hub.on(hub.app.dispatcher.remove_space(service_b.id));
    hub.on(hub.app.backends.change_state("b", stop_b(&hub)))
        .unwrap();
    fakes.clear();
    refuses_everywhere(&hub, &fakes, &service_b, &job_b, ErrorCode::BackendStopped);
    hub.stop();

    // Not configured: every path refuses with `backend.missing`.
    let hub = Hub::start(dir.path(), &fakes, false, "");
    fakes.clear();
    refuses_everywhere(&hub, &fakes, &service_b, &job_b, ErrorCode::BackendMissing);
    let refused = hub
        .on(hub.app.deployer.delete_space(job_b.id, None))
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::BackendMissing);
    fakes.untouched("a deletion on a missing backend");
    hub.stop();
}

/// Deployments, runs, instances and the environment's check of the two
/// spaces on `b` refuse with `code`, and no fake is asked anything.
fn refuses_everywhere(hub: &Hub, fakes: &Fakes, service: &Space, job: &Space, code: ErrorCode) {
    // A deployment is refused at its plan phase, where the backend is
    // chosen (4.1-C): on a stopped backend with `backend.stopped`, and on
    // one that is no longer configured with `backend.unknown` (C32).
    let deployment_code = match code {
        ErrorCode::BackendMissing => ErrorCode::BackendUnknown,
        code => code,
    };
    let (got, message) = hub.deploy(service.id, &service_files_again()).unwrap_err();
    assert_eq!(got, deployment_code, "a deployment: {message}");
    let (got, message) = hub
        .deploy(job.id, &script(&project("job", "script-bash")))
        .unwrap_err();
    assert_eq!(got, deployment_code, "a deployment of a job: {message}");
    // An instance asked for by a request.
    let acquired = hub.on(hub.app.dispatcher.acquire(service.id, Request::page()));
    assert!(acquired.lease().is_none());
    hub.on(async { tokio::time::sleep(Duration::from_millis(50)).await });
    // A run asked for: it ends without reaching any backend.
    let run = hub
        .on(hub.app.deployer.request_run(job.id, Some(hub.user)))
        .unwrap();
    hub.until("the run to end", |hub| {
        hub.on(hub.app.deployer.run(run.id))
            .unwrap()
            .state
            .is_terminal()
    });
    assert_ne!(
        hub.on(hub.app.deployer.run(run.id)).unwrap().state,
        RunState::Succeeded
    );
    // The space's backend is named, not another's protections.
    let missing = hub
        .app
        .missing_protections(service, &openseat_hub::state::DEPLOYMENT_WORK);
    if code == ErrorCode::BackendMissing {
        assert_eq!(missing.unwrap_err().code, ErrorCode::BackendMissing);
    }
    fakes.untouched("a backend that is not open");
}

fn service_files_again() -> Vec<(&'static str, &'static str)> {
    // Another lockfile: a new environment would be built, if anything
    // were.
    vec![
        ("openseat.toml", SVC_PROJECT),
        ("main.py", "app = None\n"),
        ("uv.lock", LOCK_AGAIN),
    ]
}

const LOCK_AGAIN: &str = "version = 1\nrequires-python = \">=3.12\"\n\n[[package]]\nname = \"fastapi\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"uvicorn\"\nversion = \"0.1.0\"\n";

const SVC_PROJECT: &str = "schema_version = 1\n\n[space]\nname = \"svc\"\ntype = \"fastapi\"\n";

/// Every way of building a Hub goes through the refusals of a start: a
/// test that gives backends cannot pass them by.
#[test]
fn building_with_given_backends_refuses_what_every_start_refuses() {
    let dir = temp();
    let socket = dir.path().join("pam.sock");
    std::fs::write(&socket, b"").unwrap();
    let text = format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
         [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\
         [[auth.providers]]\nid = \"host\"\nname = \"This server\"\ntype = \"pam\"\n\
         socket = \"{1}\"\n",
        dir.path().display(),
        socket.display()
    );
    let config = HubConfig::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let refused = runtime
        .block_on(startup::build_with_backends(
            config,
            None,
            Arc::new(openseat_auth::SystemClock),
            openseat_hub::eval_child::Checker::new(env!("CARGO_BIN_EXE_openseat-hub")),
            Arc::new(openseat_dispatch::SystemClock::new()),
            Vec::new(),
        ))
        .err()
        .expect("the Hub is refused");
    assert!(refused.contains("the testing backend"), "{refused}");
    assert!(!dir.path().join("data").exists());
}

/// A backend given for an entry that is not of the `test` kind, or for no
/// entry at all, is refused: production builds its backends itself.
#[test]
fn a_test_gives_only_backends_of_the_test_kind() {
    let dir = temp();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let build = |given: Vec<(String, Arc<dyn KindBackend>)>| {
        runtime.block_on(startup::build_with_backends(
            config(dir.path(), false, ""),
            None,
            Arc::new(openseat_auth::SystemClock),
            openseat_hub::eval_child::Checker::new(env!("CARGO_BIN_EXE_openseat-hub")),
            Arc::new(openseat_dispatch::SystemClock::new()),
            given,
        ))
    };
    let refused = build(Vec::new()).err().expect("`a` is given by the test");
    assert!(
        refused.contains("`a`") && refused.contains("given by the test"),
        "{refused}"
    );
    let fake: Arc<dyn KindBackend> = Arc::new(FakeBackend::new());
    let refused = build(vec![
        ("a".to_owned(), fake.clone()),
        ("other".to_owned(), fake),
    ])
    .err()
    .expect("no entry is named `other`");
    assert!(refused.contains("`other`"), "{refused}");
}

/// A backend that counts its own capacity must be given its limits.
#[test]
fn a_backend_of_its_own_capacity_needs_its_limits() {
    let dir = temp();
    let fakes = Fakes::new();
    fakes
        .b
        .update_capabilities(|caps| caps.capacity = openseat_exec::Capacity::Own);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let build = |b_more: &str| {
        runtime.block_on(startup::build_with_backends(
            config(dir.path(), true, b_more),
            None,
            Arc::new(openseat_auth::SystemClock),
            openseat_hub::eval_child::Checker::new(env!("CARGO_BIN_EXE_openseat-hub")),
            Arc::new(openseat_dispatch::SystemClock::new()),
            vec![
                (
                    "a".to_owned(),
                    Arc::new(fakes.a.clone()) as Arc<dyn KindBackend>,
                ),
                ("b".to_owned(), Arc::new(fakes.b.clone())),
            ],
        ))
    };
    let refused = build("").err().expect("`b` has no limits");
    assert!(
        refused.contains("`b`") && refused.contains("max_instances"),
        "{refused}"
    );
    let app = build("max_instances = 1\n").unwrap();
    runtime.block_on(app.store.close());
}

// ---- Piece 4.1-C: choosing a backend, and its state ----

/// The configuration of `config`, with `default = true` on `b`.
fn config_b_default(dir: &Path) -> HubConfig {
    let text = format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8443\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
         [[backends]]\nname = \"a\"\nkind = \"test\"\n\
         [[backends]]\nname = \"b\"\nkind = \"test\"\ndefault = true\n",
        dir.display()
    );
    HubConfig::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"))
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// What a route answered: the status, the body, and the error's code.
struct Answer {
    status: u16,
    body: serde_json::Value,
    code: Option<String>,
}

impl Hub {
    /// A token of the administrator with every scope, from the one-time
    /// password this Hub made.
    fn token(&self) -> String {
        let otp = self.otp.clone().expect("this Hub made the administrator");
        self.on(async {
            let client: std::net::IpAddr = [127, 0, 0, 1].into();
            let mut request = openseat_types::api::auth::TokenRequest {
                username: "admin".to_owned(),
                password: otp,
                label: "test".to_owned(),
                admin: true,
                provider: None,
            };
            let refused = self
                .app
                .auth
                .exchange_password(&request, client)
                .await
                .unwrap_err();
            let change: openseat_types::api::auth::PasswordChangeRequired =
                serde_json::from_value(refused.detail.unwrap()).unwrap();
            let password = "a password of the test";
            self.app
                .auth
                .change_password_with_token(&change.change_token, password, Some(client))
                .await
                .unwrap();
            request.password = password.to_owned();
            self.app
                .auth
                .exchange_password(&request, client)
                .await
                .unwrap()
                .token
        })
    }

    /// Sends one request to the API.
    fn api(
        &self,
        token: &str,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Answer {
        use http_body_util::BodyExt;
        use tower::ServiceExt;
        self.on(async {
            let mut request = axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header("authorization", format!("Bearer {token}"));
            if body.is_some() {
                request = request.header("content-type", "application/json");
            }
            let body = body.map(|b| b.to_string()).unwrap_or_default();
            let mut request = request.body(axum::body::Body::from(body)).unwrap();
            request.extensions_mut().insert(openseat_hub::api::Ctx {
                request_id: "test-request".to_owned(),
                client: [127, 0, 0, 1].into(),
                https: false,
            });
            let response = openseat_hub::api::router(Arc::clone(&self.app))
                .oneshot(request)
                .await
                .unwrap();
            let (parts, body) = response.into_parts();
            let bytes = body.collect().await.unwrap().to_bytes();
            Answer {
                status: parts.status.as_u16(),
                body: serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
                code: parts
                    .extensions
                    .get::<openseat_hub::api::ErrorMark>()
                    .map(|mark| mark.0.code.as_str().to_owned()),
            }
        })
    }

    /// Sets a backend's state through the API.
    fn set_state(&self, token: &str, name: &str, state: &str) -> Answer {
        self.api(
            token,
            "POST",
            &openseat_types::api::backends::state_path(name),
            Some(serde_json::json!({ "state": state })),
        )
    }

    /// What the proxy's slots answer for a page request of `space`: the
    /// code of a refusal, or `None` when a slot or the starting page is
    /// given.
    fn page(&self, space: SpaceId) -> Option<ErrorCode> {
        use openseat_proxy::{DispatcherSlots, Grant, Slots};
        let slots = openseat_hub::state::BackendSlots {
            slots: DispatcherSlots::new(
                Arc::new(self.app.dispatcher.clone()),
                Arc::new(openseat_hub::state::BackendConnector(Arc::clone(
                    &self.app.backends,
                ))),
            ),
            store: self.app.store.clone(),
            backends: Arc::clone(&self.app.backends),
            respec: None,
            respecced: Default::default(),
        };
        match self.on(slots.acquire(space, Request::page())) {
            Grant::Refused(refusal) => Some(refusal.code),
            Grant::Granted(_) | Grant::Wait(_) => None,
        }
    }

    /// The `backend.state_changed` events, oldest first, as (actor, from,
    /// to, backend).
    fn state_changes(&self) -> Vec<(Option<UserId>, String, String, String)> {
        use openseat_store::repo::EventRepo;
        self.on(async { tokio::time::sleep(Duration::from_millis(50)).await });
        self.on(self.app.events.flush());
        let mut events = self
            .on(self.app.store.list_events(None, None, 500))
            .unwrap();
        events.reverse();
        events
            .into_iter()
            .filter(|e| e.kind == "backend.state_changed")
            .map(|e| {
                let text = |key: &str| e.detail[key].as_str().unwrap_or_default().to_owned();
                (e.actor_id, text("from"), text("to"), text("backend"))
            })
            .collect()
    }

    fn backend<'a>(list: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
        list.as_array()
            .unwrap()
            .iter()
            .find(|b| b["name"] == name)
            .unwrap_or_else(|| panic!("no `{name}` in {list}"))
    }
}

fn project_on(name: &str, content_type: &str, backend: &str) -> String {
    format!(
        "{}\n[backend]\nname = \"{backend}\"\n",
        project(name, content_type)
    )
}

/// [4.1-C] `admin backends close <default>` is `409` `backend.is_default`.
/// Closing `b` leaves its instances serving, lets a redeployment of a space
/// on it succeed, survives a restart, and refuses a new space's first
/// deployment. Stopping `b` stops its instances and its runs; its spaces
/// answer `503` `backend.stopped`; `open` lets them start again. Stopping
/// the default does the same to its spaces, and a new space without
/// `[backend]` then fails with `backend.stopped`. Each change is a
/// `backend.state_changed` event with its actor.
#[test]
fn an_administrator_closes_stops_and_opens_a_backend() {
    let dir = temp();
    let fakes = Fakes::new();
    let hub = Hub::start(dir.path(), &fakes, true, "");
    let token = hub.token();
    let svc = hub.space("svc", "fastapi", None);
    hub.deploy(
        svc.id,
        &service(&project_on("svc", "fastapi", "b"), UV_LOCK),
    )
    .unwrap();
    let job = hub.space("job", "script-bash", None);
    hub.deploy(job.id, &script(&project_on("job", "script-bash", "b")))
        .unwrap();
    hub.until("an instance of `svc` on b", |hub| {
        hub.on(hub.app.dispatcher.acquire(svc.id, Request::page()))
            .lease()
            .is_some()
    });

    // The list: both, with their spaces and instances.
    let list = hub.api(&token, "GET", "/api/v1/admin/backends", None);
    assert_eq!(list.status, 200, "{}", list.body);
    let a = Hub::backend(&list.body, "a");
    assert_eq!(
        (a["default"].clone(), a["state"].clone()),
        (true.into(), "open".into())
    );
    let b = Hub::backend(&list.body, "b");
    assert_eq!(b["state"], "open");
    assert_eq!(b["spaces"], 2);
    assert_eq!(b["kind"], "test");
    assert_eq!(b["instances"], 1, "{b}");

    // The default cannot be closed; what is not a backend is not found,
    // and `missing` is not a state to set.
    let refused = hub.set_state(&token, "a", "closed");
    assert_eq!(refused.status, 409);
    assert_eq!(refused.code.as_deref(), Some("backend.is_default"));
    let refused = hub.set_state(&token, "nowhere", "open");
    assert_eq!(refused.status, 404);
    assert_eq!(refused.code.as_deref(), Some("request.not_found"));
    let refused = hub.set_state(&token, "b", "missing");
    assert_eq!(refused.status, 400, "{}", refused.body);

    // Closed: its spaces go on, a new space is refused.
    let closed = hub.set_state(&token, "b", "closed");
    assert_eq!(closed.status, 200, "{}", closed.body);
    assert_eq!(closed.body["state"], "closed");
    assert!(
        hub.on(hub.app.dispatcher.acquire(svc.id, Request::page()))
            .lease()
            .is_some()
    );
    hub.deploy(job.id, &script(&project_on("job", "script-bash", "b")))
        .unwrap();
    let new = hub.space("new", "script-bash", None);
    let (code, message) = hub
        .deploy(new.id, &script(&project_on("new", "script-bash", "b")))
        .unwrap_err();
    assert_eq!(code, ErrorCode::BackendClosed, "{message}");
    assert_eq!(hub.on(hub.app.store.space_backend(new.id)).unwrap(), None);
    let user = hub.user;
    hub.stop();
    let hub = Hub::start(dir.path(), &fakes, true, "");
    let list = hub.api(&token, "GET", "/api/v1/admin/backends", None);
    assert_eq!(Hub::backend(&list.body, "b")["state"], "closed");

    // Stopped: its instances and its runs stop, its spaces are
    // unavailable, a deployment is refused.
    fakes.b.set_run_behaviour(RunBehaviour::Hangs);
    let run = hub
        .on(hub.app.deployer.request_run(job.id, Some(user)))
        .unwrap();
    hub.until("the run to start on b", |_| {
        fakes.b.running_runs().contains(&run.id)
    });
    hub.until("an instance of `svc` on b", |hub| {
        hub.on(hub.app.dispatcher.acquire(svc.id, Request::page()))
            .lease()
            .is_some()
    });
    fakes.clear();
    let stopped = hub.set_state(&token, "b", "stopped");
    assert_eq!(stopped.status, 200, "{}", stopped.body);
    assert_eq!(stopped.body["state"], "stopped");
    assert_eq!(stopped.body["instances"], 0);
    assert!(has(&fakes.b, |c| matches!(c, Call::Stop { .. })));
    hub.until("the run to be stopped", |hub| {
        hub.on(hub.app.deployer.run(run.id))
            .unwrap()
            .state
            .is_terminal()
    });
    assert!(has(
        &fakes.b,
        |c| matches!(c, Call::StopRun { run: r } if *r == run.id)
    ));
    assert!(hub.app.dispatcher.status(svc.id).is_none());
    assert_eq!(hub.page(svc.id), Some(ErrorCode::BackendStopped));
    assert_eq!(ErrorCode::BackendStopped.http_status(), Some(503));
    let (code, message) = hub
        .deploy(job.id, &script(&project_on("job", "script-bash", "b")))
        .unwrap_err();
    assert_eq!(code, ErrorCode::BackendStopped, "{message}");
    assert!(fakes.a.calls().is_empty(), "{:?}", fakes.a.calls());

    // Open: the space starts again.
    let opened = hub.set_state(&token, "b", "open");
    assert_eq!(opened.status, 200, "{}", opened.body);
    hub.until("an instance of `svc` on b again", |hub| {
        hub.on(hub.app.dispatcher.acquire(svc.id, Request::page()))
            .lease()
            .is_some()
    });
    assert_eq!(hub.page(svc.id), None);

    // The default stopped: a new space without `[backend]` is refused.
    let on_a = hub.space("on-a", "script-bash", None);
    assert_eq!(hub.set_state(&token, "a", "stopped").status, 200);
    let (code, message) = hub
        .deploy(on_a.id, &script(&project("on-a", "script-bash")))
        .unwrap_err();
    assert_eq!(code, ErrorCode::BackendStopped, "{message}");
    assert_eq!(hub.set_state(&token, "a", "open").status, 200);
    hub.deploy(on_a.id, &script(&project("on-a", "script-bash")))
        .unwrap();

    let changes = hub.state_changes();
    let expected: Vec<(Option<UserId>, String, String, String)> = [
        ("open", "closed", "b"),
        ("closed", "stopped", "b"),
        ("stopped", "open", "b"),
        ("open", "stopped", "a"),
        ("stopped", "open", "a"),
    ]
    .into_iter()
    .map(|(from, to, name)| (Some(user), from.into(), to.into(), name.into()))
    .collect();
    assert_eq!(changes, expected);
    hub.stop();
}

/// [4.1-C] With `default = true` moved onto `b` while the database records
/// `b` as `closed`, the Hub refuses to start and names both ways out;
/// `openseat-hub backend open b` refuses while a Hub holds the database;
/// after it, the Hub starts.
#[test]
fn a_closed_default_refuses_the_start_until_it_is_opened() {
    let dir = temp();
    let fakes = Fakes::new();
    let hub = Hub::start(dir.path(), &fakes, true, "");
    let token = hub.token();
    assert_eq!(hub.set_state(&token, "b", "closed").status, 200);
    // The offline command does not change a database a Hub holds.
    let refused = hub
        .on(openseat_hub::backend_records::open_offline(
            &config_b_default(dir.path()),
            "b",
        ))
        .unwrap_err();
    assert!(
        refused.contains("while the Hub service is stopped"),
        "{refused}"
    );
    hub.stop();

    let refused = Hub::build(runtime(), &fakes, config_b_default(dir.path()), true)
        .err()
        .expect("a closed default refuses the start");
    assert!(refused.contains("`b` is closed"), "{refused}");
    assert!(refused.contains("move `default = true` back"), "{refused}");
    assert!(refused.contains("openseat-hub backend open b"), "{refused}");

    let rt = runtime();
    let said = rt
        .block_on(openseat_hub::backend_records::open_offline(
            &config_b_default(dir.path()),
            "b",
        ))
        .unwrap();
    assert!(said.contains("is open (it was closed)"), "{said}");
    drop(rt);
    let hub = Hub::build(runtime(), &fakes, config_b_default(dir.path()), true).unwrap();
    assert_eq!(
        hub.on(hub.app.backends.state_of("b")).unwrap(),
        openseat_types::api::backends::BackendState::Open
    );
    let changes = hub.state_changes();
    assert_eq!(changes.len(), 2, "{changes:?}");
    assert_eq!(
        (changes[1].0, changes[1].2.as_str()),
        (None, "open"),
        "the offline command acts for no user"
    );
    hub.stop();
}

/// [4.1-C] With `b`'s entry removed while a space is on it, the Hub
/// starts; `admin backends` shows `b` `missing`; the space is
/// `platform_changed` with `state_detail` `backend_missing`; a request to
/// it is `503` `backend.missing`; a deployment fails with
/// `backend.unknown`; deleting it is `503` `backend.missing`, and succeeds
/// after the entry is put back. An entry named `b` of another kind is
/// refused at start.
#[test]
fn a_space_on_a_removed_entry_is_unavailable_until_the_entry_is_back() {
    let dir = temp();
    let fakes = Fakes::new();
    let hub = Hub::start(dir.path(), &fakes, true, "");
    let token = hub.token();
    let svc = hub.space("svc", "fastapi", None);
    hub.deploy(
        svc.id,
        &service(&project_on("svc", "fastapi", "b"), UV_LOCK),
    )
    .unwrap();
    hub.stop();

    let hub = Hub::start(dir.path(), &fakes, false, "");
    let list = hub.api(&token, "GET", "/api/v1/admin/backends", None);
    assert_eq!(list.status, 200, "{}", list.body);
    let b = Hub::backend(&list.body, "b");
    assert_eq!(
        (b["state"].clone(), b["spaces"].clone()),
        ("missing".into(), 1.into())
    );
    let shown = hub.api(&token, "GET", "/api/v1/spaces/svc", None);
    assert_eq!(shown.status, 200, "{}", shown.body);
    assert_eq!(shown.body["state"], "platform_changed");
    assert_eq!(shown.body["state_detail"], "backend_missing");
    assert_eq!(shown.body["backend"], "b");
    assert_eq!(hub.page(svc.id), Some(ErrorCode::BackendMissing));
    let (code, message) = hub
        .deploy(
            svc.id,
            &service(&project_on("svc", "fastapi", "b"), UV_LOCK),
        )
        .unwrap_err();
    assert_eq!(code, ErrorCode::BackendUnknown, "{message}");
    let refused = hub.api(&token, "DELETE", "/api/v1/spaces/svc", None);
    assert_eq!(refused.status, 503, "{}", refused.body);
    assert_eq!(refused.code.as_deref(), Some("backend.missing"));
    // An entry named `b` of another kind is refused.
    let clash = hub
        .on(openseat_hub::backend_records::at_start(
            &hub.app.store,
            &hub.app.config,
            &[
                ("a".to_owned(), "test".to_owned()),
                ("b".to_owned(), "process".to_owned()),
            ],
            hub.app.now(),
        ))
        .unwrap_err();
    assert!(clash.contains("`b` is of kind `process`"), "{clash}");
    assert!(
        fakes
            .a
            .calls()
            .iter()
            .all(|c| !matches!(c, Call::Prepare { .. } | Call::Start { .. }))
    );
    hub.stop();

    let hub = Hub::start(dir.path(), &fakes, true, "");
    let deleted = hub.api(&token, "DELETE", "/api/v1/spaces/svc", None);
    assert!(deleted.status < 300, "{} {}", deleted.status, deleted.body);
    hub.stop();
}

/// [4.1-E] A move end to end through the API, with two `test` fakes that
/// share the neutral form: refused with `400` `request.invalid` while `b`
/// is of a kind that does not move; then the space stops, its data goes
/// from `a` to `b`, and it serves on `b`. The rebuild shows the target,
/// and `space.moved` is written.
#[test]
fn a_space_moves_to_another_backend_through_the_api() {
    let dir = temp();
    let fakes = Fakes::new();
    fakes.a.share_moving_with(&fakes.b);
    let hub = Hub::start(dir.path(), &fakes, true, "");
    let token = hub.token();
    let space = hub.space("sales", "fastapi", None);
    hub.deploy(space.id, &service(&project("sales", "fastapi"), UV_LOCK))
        .unwrap();
    assert_eq!(
        hub.on(hub.app.store.space_backend(space.id))
            .unwrap()
            .as_deref(),
        Some("a")
    );
    fakes.a.write_space_file(space.id, "notes.txt", "kept");
    let body = serde_json::json!({ "spaces": ["sales"], "to_backend": "b" });

    // A kind that does not move.
    fakes.b.set_moves(false);
    let refused = hub.api(&token, "POST", "/api/v1/admin/rebuilds", Some(body.clone()));
    assert_eq!(refused.status, 400, "{}", refused.body);
    assert_eq!(refused.code.as_deref(), Some("request.invalid"));
    assert!(
        refused.body["message"]
            .as_str()
            .unwrap()
            .contains("moves need a kind that supports them"),
        "{}",
        refused.body
    );
    fakes.b.set_moves(true);
    assert_eq!(hub.page(space.id), None, "nothing stopped");

    let started = hub.api(&token, "POST", "/api/v1/admin/rebuilds", Some(body));
    assert_eq!(started.status, 202, "{}", started.body);
    assert_eq!(started.body["to_backend"], "b");
    let id: openseat_types::id::RebuildId = started.body["id"].as_str().unwrap().parse().unwrap();
    let path = openseat_types::api::rebuilds::rebuild_path(&id);
    let mut done = serde_json::Value::Null;
    hub.until("the move to end", |hub| {
        done = hub.api(&token, "GET", &path, None).body;
        done["state"] == "finished" && done["spaces"][0]["state"] != "deploying"
    });
    assert_eq!(done["spaces"][0]["state"], "succeeded", "{done}");
    assert!(done["spaces"][0].get("phase").is_none_or(|p| p.is_null()));
    assert_eq!(
        hub.on(hub.app.store.space_backend(space.id))
            .unwrap()
            .as_deref(),
        Some("b")
    );
    assert_eq!(fakes.b.space_files(space.id).unwrap()["notes.txt"], "kept");
    assert_eq!(fakes.a.space_files(space.id), None);
    assert!(!fakes.a.handed_over(space.id));
    assert!(has(
        &fakes.a,
        |c| matches!(c, Call::HandOverSpace { space: s } if *s == space.id)
    ));
    assert!(has(
        &fakes.b,
        |c| matches!(c, Call::TakeSpace { space: s } if *s == space.id)
    ));
    assert_eq!(hub.page(space.id), None, "it serves on `b`");
    hub.on(hub.app.events.flush());
    let events = {
        use openseat_store::repo::EventRepo;
        hub.on(hub.app.store.list_events(None, None, 500)).unwrap()
    };
    let moved = events
        .iter()
        .find(|e| e.kind == "space.moved")
        .expect("space.moved is written");
    assert_eq!(moved.detail["from"], "a");
    assert_eq!(moved.detail["to"], "b");
    assert_eq!(moved.detail["handed_over"], true);
    hub.stop();
}

/// C114(6): the safeguards apply to a move as to a start. A space that
/// holds a secret, or is public, does not move onto a backend found
/// unprotected, whatever `allow_weaker` says; once it holds neither, it
/// moves there with `allow_weaker`.
#[test]
fn a_space_with_a_secret_or_public_does_not_move_onto_an_unprotected_backend() {
    let dir = temp();
    let fakes = Fakes::new();
    fakes.a.share_moving_with(&fakes.b);
    let hub = Hub::start(dir.path(), &fakes, true, "");
    let token = hub.token();
    let space = hub.space("sales", "fastapi", None);
    hub.deploy(space.id, &service(&project("sales", "fastapi"), UV_LOCK))
        .unwrap();
    let secret = "/api/v1/spaces/sales/secrets/API_KEY";
    let set = hub.api(
        &token,
        "PUT",
        secret,
        Some(serde_json::json!({ "value": "a value" })),
    );
    assert!(set.status < 300, "{} {}", set.status, set.body);
    // A secret is stored by its change, after the answer.
    let change_over = |answer: &Answer| {
        let path = format!("/api/v1/changes/{}", answer.body["id"].as_str().unwrap());
        hub.until("the secret's change to end", |hub| {
            let shown = hub.api(&token, "GET", &path, None);
            matches!(
                shown.body["state"].as_str(),
                Some("succeeded" | "failed" | "cancelled")
            )
        });
    };
    change_over(&set);
    fakes.b.set_protection(
        Protection::DistinctIdentity,
        Established::missing("not on b"),
        Established::missing("not on b"),
    );
    let body = serde_json::json!({
        "spaces": ["sales"],
        "to_backend": "b",
        "allow_weaker": true,
    });
    let refused = hub.api(&token, "POST", "/api/v1/admin/rebuilds", Some(body.clone()));
    assert_eq!(refused.status, 409, "{}", refused.body);
    assert_eq!(
        refused.code.as_deref(),
        Some("safeguards.backend_unprotected")
    );
    assert!(
        refused.body["message"].as_str().unwrap().contains("secret"),
        "{}",
        refused.body
    );
    assert_eq!(hub.page(space.id), None, "nothing stopped");

    // Public, with no secret: refused too.
    let deleted = hub.api(&token, "DELETE", secret, None);
    assert!(deleted.status < 300, "{} {}", deleted.status, deleted.body);
    change_over(&deleted);
    let mut public = hub.on(hub.app.store.space(space.id)).unwrap().unwrap();
    public.visibility = openseat_types::project::Visibility::Public;
    hub.on(hub.app.store.update_space(&public)).unwrap();
    let refused = hub.api(&token, "POST", "/api/v1/admin/rebuilds", Some(body.clone()));
    assert_eq!(refused.status, 409, "{}", refused.body);
    assert_eq!(
        refused.code.as_deref(),
        Some("safeguards.backend_unprotected")
    );

    // Neither: it moves.
    let mut private = hub.on(hub.app.store.space(space.id)).unwrap().unwrap();
    private.visibility = openseat_types::project::Visibility::Private;
    hub.on(hub.app.store.update_space(&private)).unwrap();
    let started = hub.api(&token, "POST", "/api/v1/admin/rebuilds", Some(body));
    assert_eq!(started.status, 202, "{}", started.body);
    let id: openseat_types::id::RebuildId = started.body["id"].as_str().unwrap().parse().unwrap();
    let path = openseat_types::api::rebuilds::rebuild_path(&id);
    let mut done = serde_json::Value::Null;
    hub.until("the move to end", |hub| {
        done = hub.api(&token, "GET", &path, None).body;
        done["state"] == "finished" && done["spaces"][0]["state"] != "deploying"
    });
    assert_eq!(done["spaces"][0]["state"], "succeeded", "{done}");
    hub.stop();
}

/// [R2, C139(2)] Each column gates its own work at the API too: a backend
/// whose runs' column lacks a required protection that its instances'
/// and builds' have deploys and is ready, and refuses a run of a job
/// with `isolation.protection_missing`; one whose instances' column
/// lacks it, the runs' having it, refuses deployments and is not ready,
/// and does not refuse runs for it. The fake's columns are set apart
/// (its `set_protection` copies the instances' state into the runs').
/// Mutation caught: `has_protection` reading every column.
#[test]
fn the_api_gates_each_work_by_its_own_column() {
    use openseat_exec::Work;
    use openseat_hub::state::{DEPLOYMENT_WORK, RUN_WORK};
    let dir = temp();
    let fakes = Fakes::new();
    fakes.a.set_protection_for(
        Protection::FsIsolation,
        Work::Runs,
        Established::missing("not for runs on this fake"),
    );
    // The default backend requires it: `admin status` speaks of it.
    let mut config = config(dir.path(), false, "");
    config.backends[0].require = Some(vec![openseat_types::config::Protection::FsIsolation]);
    let hub = Hub::build(runtime(), &fakes, config, false).unwrap();
    let token = hub.token();
    let job = hub.space("job", "script-bash", None);
    hub.deploy(job.id, &script(&project("job", "script-bash")))
        .unwrap();
    assert_eq!(
        hub.app
            .missing_protections(&job, &DEPLOYMENT_WORK)
            .unwrap()
            .1,
        Vec::new()
    );
    assert_eq!(
        hub.app.missing_protections(&job, &RUN_WORK).unwrap().1,
        vec![openseat_types::config::Protection::FsIsolation]
    );
    let status = hub.api(&token, "GET", "/api/v1/admin/status", None);
    assert_eq!(status.status, 200, "{}", status.body);
    assert_eq!(status.body["backend"]["ready"], true, "{}", status.body);
    let refused = hub.api(
        &token,
        "POST",
        "/api/v1/spaces/job/runs",
        Some(serde_json::json!({})),
    );
    assert_eq!(
        refused.code.as_deref(),
        Some("isolation.protection_missing"),
        "{}",
        refused.body
    );

    // The other way round: the instances' column lacks it.
    fakes
        .a
        .set_protection_for(Protection::FsIsolation, Work::Runs, Established::Tested);
    fakes.a.set_protection_for(
        Protection::FsIsolation,
        Work::Instances,
        Established::missing("not for instances on this fake"),
    );
    assert_eq!(
        hub.app
            .missing_protections(&job, &DEPLOYMENT_WORK)
            .unwrap()
            .1,
        vec![openseat_types::config::Protection::FsIsolation]
    );
    assert_eq!(
        hub.app.missing_protections(&job, &RUN_WORK).unwrap().1,
        Vec::new()
    );
    let status = hub.api(&token, "GET", "/api/v1/admin/status", None);
    assert_eq!(status.body["backend"]["ready"], false, "{}", status.body);
    let asked = hub.api(
        &token,
        "POST",
        "/api/v1/spaces/job/runs",
        Some(serde_json::json!({})),
    );
    assert_ne!(
        asked.code.as_deref(),
        Some("isolation.protection_missing"),
        "{}",
        asked.body
    );
}

/// [C149(4)] A run that waits because its backend refuses its runtime is
/// shown as waiting, with the refusal as the reason of its wait, where its
/// owner sees the run: the run of the API is `queued` with the reason
/// `backend.runtime_refused` and a sentence that names the refusal. The
/// reason is not stored, and goes when the run starts: once a start let
/// through as the test is seen, the run ends with no reason. Mutation
/// caught: the held run shown as a plain `queued` run.
#[test]
fn a_run_held_by_a_refusal_of_the_runtime_is_shown_as_waiting_with_the_reason() {
    let dir = temp();
    let fakes = Fakes::new();
    let hub = Hub::start(dir.path(), &fakes, false, "");
    let token = hub.token();
    let space = hub.space("job", "script-bash", None);
    hub.deploy(space.id, &script(&project("job", "script-bash")))
        .unwrap();
    fakes
        .a
        .set_runtime_refusal(Some("no source of liveness sees the containers"));
    let run = hub
        .on(hub.app.deployer.request_run(space.id, Some(hub.user)))
        .unwrap();
    let path = format!("/api/v1/runs/{}", run.id);
    hub.until("the held run to be shown as waiting", |hub| {
        hub.api(&token, "GET", &path, None).body["reason"] == "backend.runtime_refused"
    });
    let shown = hub.api(&token, "GET", &path, None);
    assert_eq!(shown.status, 200, "{}", shown.body);
    assert_eq!(shown.body["state"], "queued", "{}", shown.body);
    let message = shown.body["message"].as_str().unwrap_or_default();
    assert!(message.contains("the run waits"), "{message}");
    assert!(
        message.contains("no source of liveness sees the containers"),
        "{message}"
    );
    assert!(!has(&fakes.a, |c| matches!(c, Call::StartRun { .. })));
    // Nothing of the wait is stored with the run.
    let stored = hub.on(hub.app.deployer.run(run.id)).unwrap();
    assert_eq!(stored.reason, None, "{stored:?}");

    // The test start is seen: the run runs, and ends with no reason.
    fakes.a.set_runtime_sees(true);
    hub.on(openseat_exec::Backend::retry_runtime(&fakes.a))
        .unwrap();
    hub.until("the run to end", |hub| {
        hub.api(&token, "GET", &path, None).body["state"] == "succeeded"
    });
    let ended = hub.api(&token, "GET", &path, None);
    assert!(ended.body["reason"].is_null(), "{}", ended.body);
    hub.stop();
}

/// [C152(3)] A run that waits because its backend cannot yet remove what
/// an earlier start of the run left is shown as waiting, with that as
/// the reason of its wait, where its owner sees the run: the run of the
/// API is `queued` with the reason `backend.runtime_unavailable` and a
/// sentence with the backend's words. The reason is not stored.
/// Mutation caught: the run shown as running, or as a plain `queued`
/// run.
#[test]
fn a_run_that_waits_for_the_removal_of_an_earlier_try_is_shown_with_the_reason() {
    let dir = temp();
    let fakes = Fakes::new();
    let hub = Hub::start(dir.path(), &fakes, false, "");
    let token = hub.token();
    let space = hub.space("job", "script-bash", None);
    hub.deploy(space.id, &script(&project("job", "script-bash")))
        .unwrap();
    fakes
        .a
        .set_run_behaviour(RunBehaviour::StartFails(openseat_exec::error::busy(
            openseat_exec::error::EARLIER_TRY,
            "scripted fault: the container of an earlier start cannot be removed yet",
        )));
    let run = hub
        .on(hub.app.deployer.request_run(space.id, Some(hub.user)))
        .unwrap();
    let path = format!("/api/v1/runs/{}", run.id);
    hub.until("the run to be shown as waiting", |hub| {
        hub.api(&token, "GET", &path, None).body["reason"] == "backend.runtime_unavailable"
    });
    let shown = hub.api(&token, "GET", &path, None);
    assert_eq!(shown.status, 200, "{}", shown.body);
    assert_eq!(shown.body["state"], "queued", "{}", shown.body);
    let message = shown.body["message"].as_str().unwrap_or_default();
    assert!(message.contains("the run waits"), "{message}");
    assert!(message.contains("cannot be removed yet"), "{message}");
    // Nothing of the wait is stored with the run but its time.
    let stored = hub.on(hub.app.deployer.run(run.id)).unwrap();
    assert_eq!(stored.reason, None, "{stored:?}");
    assert_eq!(stored.attempt, 1, "{stored:?}");
    hub.stop();
}

/// [C150(2)] A run is shown with the refusal only while its backend
/// refuses. The second run of a job that queues is found held at a try
/// that is not seen. Once the first run is seen and runs on, the refusal
/// has ended; the second run still waits, for the first, and is shown as
/// a plain `queued` run. Mutation caught: the reason kept until the run
/// stops waiting.
#[test]
fn a_run_is_shown_with_the_refusal_only_while_its_backend_refuses() {
    let dir = temp();
    let fakes = Fakes::new();
    let hub = Hub::start(dir.path(), &fakes, false, "");
    let token = hub.token();
    let space = hub.space("job", "script-bash", None);
    let queues = format!(
        "{}\n[job]\nconcurrency = \"queue\"\n",
        project("job", "script-bash")
    );
    hub.deploy(space.id, &script(&queues)).unwrap();
    fakes.a.set_run_behaviour(RunBehaviour::Hangs);
    fakes
        .a
        .set_runtime_refusal(Some("no source of liveness sees the containers"));
    let first = hub
        .on(hub.app.deployer.request_run(space.id, Some(hub.user)))
        .unwrap();
    let second = hub
        .on(hub.app.deployer.request_run(space.id, Some(hub.user)))
        .unwrap();
    let (first_path, second_path) = (
        format!("/api/v1/runs/{}", first.id),
        format!("/api/v1/runs/{}", second.id),
    );
    // A try that is not seen: the first run is the test and waits again;
    // the second had no room beside it, and is found held.
    hub.on(openseat_exec::Backend::retry_runtime(&fakes.a))
        .unwrap();
    hub.until("the second run to be shown as held", |hub| {
        hub.api(&token, "GET", &second_path, None).body["reason"] == "backend.runtime_refused"
    });
    let starts = |fake: &FakeBackend| {
        fake.calls()
            .iter()
            .filter(|c| matches!(c, Call::StartRun { run } if *run == first.id))
            .count()
    };
    hub.until("the first run to wait again", |hub| {
        starts(&fakes.a) == 1 && hub.api(&token, "GET", &first_path, None).body["state"] == "queued"
    });
    // The first run is seen, and runs on.
    fakes.a.set_runtime_sees(true);
    hub.on(openseat_exec::Backend::retry_runtime(&fakes.a))
        .unwrap();
    hub.until("the first run to run", |hub| {
        starts(&fakes.a) == 2
            && hub.api(&token, "GET", &first_path, None).body["state"] == "running"
    });
    assert!(openseat_exec::Backend::runtime_refusal(&fakes.a).is_none());
    let shown = hub.api(&token, "GET", &second_path, None);
    assert_eq!(shown.body["state"], "queued", "{}", shown.body);
    assert!(shown.body["reason"].is_null(), "{}", shown.body);
    assert!(shown.body["message"].is_null(), "{}", shown.body);
    assert!(!has(
        &fakes.a,
        |c| matches!(c, Call::StartRun { run } if *run == second.id)
    ));
    hub.stop();
}

/// What `admin status` is asked with in the tests that follow: the lock
/// whose gate decides what is read, the limit of a read, and which kinds
/// of read are slow (a stand-in for a hard mount that does not answer).
mod unread {
    use openseat_hub::api::status_reads::{Probe, Role};
    use openseat_hub::hub_lock::{Confirm, HubLock, Mode};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    struct Confirmed;

    impl Confirm for Confirmed {
        fn confirm(&mut self, _: u64) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A lock on a clock the test moves; it is confirmed once, and not
    /// again, so the gate shuts 20 s after the clock is moved on.
    pub fn lock(dir: &std::path::Path) -> (Arc<HubLock>, Arc<AtomicU64>) {
        let now = Arc::new(AtomicU64::new(1_000_000));
        let read = Arc::clone(&now);
        let lock = HubLock::start(
            &dir.join("hub.lock"),
            Mode::Exclusive,
            Confirmed,
            Arc::new(move || Duration::from_millis(read.load(Ordering::SeqCst))),
            Duration::from_secs(3600),
            Box::new(|_| {}),
        )
        .unwrap();
        (Arc::new(lock), now)
    }

    pub fn probe(
        lock: &Arc<HubLock>,
        limit: Duration,
        slow: impl Fn(Role) -> Option<Duration> + Send + Sync + 'static,
    ) -> Probe {
        Probe {
            lock: Some(Arc::clone(lock)),
            limit,
            total: Duration::from_secs(10),
            // For the task as a whole (`part` is empty).
            slow: Some(Arc::new(
                move |role, part| {
                    if part.is_empty() { slow(role) } else { None }
                },
            )),
        }
    }

    /// As [`probe`], for the parts of the database's reads too.
    pub fn probe_parts(
        lock: &Arc<HubLock>,
        limit: Duration,
        total: Duration,
        slow: impl Fn(Role, &str) -> Option<Duration> + Send + Sync + 'static,
    ) -> Probe {
        Probe {
            lock: Some(Arc::clone(lock)),
            limit,
            total,
            slow: Some(Arc::new(slow)),
        }
    }
}

/// [C89, C105] While the gate of `hub.lock` is shut, `admin status` reads
/// nothing of the volume: it answers at once, says among its warnings that
/// the gate is shut and what that leaves unknown, and shows the lock's own
/// warning (since when and why). Every read of the volume here would wait
/// for an hour, so an answer that tried one would not come.
/// Mutation caught: a read made while the gate is shut.
#[test]
fn admin_status_while_the_gate_is_shut_reads_nothing_of_the_volume_and_says_so() {
    use openseat_hub::api::admin::status_with;
    use openseat_hub::api::status_reads::Role;
    use std::sync::atomic::Ordering;
    let dir = temp();
    let fakes = Fakes::new();
    let hub = Hub::build(runtime(), &fakes, config(dir.path(), false, ""), false).unwrap();
    let (lock, now) = unread::lock(dir.path());
    now.fetch_add(25_000, Ordering::SeqCst);
    let probe = unread::probe(&lock, Duration::from_secs(30), |role| match role {
        Role::Database => Some(Duration::from_secs(3600)),
        Role::Notes | Role::Credentials | Role::Tools | Role::Volumes => None,
    });
    let began = std::time::Instant::now();
    let status = hub.on(status_with(&hub.app, &probe));
    assert!(
        began.elapsed() < Duration::from_secs(10),
        "the answer waited: {:?}",
        began.elapsed()
    );
    // The lock's own warning says since when and why, as the journal does.
    let shut = status
        .warnings
        .iter()
        .find(|w| w.starts_with("hub.lock: PROBLEM: "))
        .unwrap_or_else(|| panic!("{:#?}", status.warnings));
    assert!(shut.contains("was last confirmed 25 s ago"), "{shut}");
    // What was not read is said, by role and not by path. The notes are
    // not of the volume for a kind that keeps none in files: nothing is
    // said of them.
    let said: Vec<&String> = status
        .warnings
        .iter()
        .filter(|w| w.starts_with("status: "))
        .collect();
    assert_eq!(said.len(), 1, "{:#?}", status.warnings);
    assert!(
        said[0].contains("the gate of hub.lock is shut, so the database is not read")
            && said[0].contains("shown as unknown: ")
            && said[0].contains("database")
            && said[0].contains("backends"),
        "{said:#?}"
    );
    for text in said {
        assert!(!text.contains(dir.path().to_str().unwrap()), "{text}");
    }
    assert!(
        status.unknown.contains(&"database".to_owned()),
        "{status:#?}"
    );
    assert!(
        status.unknown.contains(&"backends".to_owned()),
        "{status:#?}"
    );
    // Not read is not found absent: the database is said unknown by
    // `unknown`, not only by `available`.
    assert!(!status.database.available);
    // What the Hub holds in memory is still shown; what the store says is
    // not, and the part is named unknown.
    assert!(
        status.backends.iter().all(|b| b.state
            == openseat_types::api::backends::BackendState::Unknown
            && b.spaces == 0),
        "{:#?}",
        status.backends
    );
    // What needs no read still shows.
    assert_eq!(status.backend.name, "a");
}

/// [C89, C105] `GET /admin/backends` is bounded as `admin status` is: a
/// read of the database that never answers leaves the state, the spaces and
/// the instances unknown, named in each entry's `unknown` with why, and the
/// answer comes; a read still waiting is not begun again. When everything
/// answers, nothing is named.
/// Mutation caught: a read of the list that is not bounded; a part that is
/// shown as absent (state `open`, 0 spaces) and not as unknown.
#[test]
fn admin_backends_bounds_its_reads_and_names_the_part_that_was_not_read() {
    use openseat_hub::api::backends::list_with;
    use openseat_hub::api::status_reads::Role;
    use openseat_types::api::backends::BackendState;
    let dir = temp();
    let fakes = Fakes::new();
    let hub = Hub::build(runtime(), &fakes, config(dir.path(), false, ""), false).unwrap();
    let token = hub.token();
    let (lock, _now) = unread::lock(dir.path());
    // The route, with nothing slow, names nothing. First: a read that
    // is stuck (below) holds the kind of read back for the next answers.
    let answer = hub.api(&token, "GET", "/api/v1/admin/backends", None);
    assert_eq!(answer.status, 200, "{}", answer.body);
    let first = &answer.body.as_array().unwrap()[0];
    assert!(first.get("unknown").is_none(), "{}", answer.body);
    assert_ne!(first["state"], "unknown", "{}", answer.body);
    // A read of the database that never answers.
    let stuck = unread::probe_parts(
        &lock,
        Duration::from_millis(150),
        Duration::from_secs(10),
        |role, part| {
            (role == Role::Database && part == "database").then(|| Duration::from_secs(3600))
        },
    );
    let began = std::time::Instant::now();
    let infos = hub.on(list_with(&hub.app, &stuck)).unwrap();
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "the answer waited: {:?}",
        began.elapsed()
    );
    assert!(!infos.is_empty());
    for info in &infos {
        assert_eq!(info.unknown, vec!["database".to_owned()], "{info:#?}");
        assert_eq!(info.state, BackendState::Unknown, "{info:#?}");
        assert!(
            info.unknown_why
                .iter()
                .any(|why| why.contains("the database did not answer within 0.15 s")),
            "{info:#?}"
        );
    }
    // The read still waits: it is not begun again, and the answer is the
    // same at once, with its reason.
    let again = hub.on(list_with(&hub.app, &stuck)).unwrap();
    assert!(
        again.iter().all(|i| i.unknown == ["database"]),
        "{again:#?}"
    );
    assert!(
        again.iter().all(|i| i
            .unknown_why
            .iter()
            .any(|why| why.contains("an earlier look that still waits"))),
        "{again:#?}"
    );
}

/// [C89, C105] While the gate of `hub.lock` is shut `GET /admin/backends`
/// reads nothing of the volume, however long a read would take, and says
/// that the gate is why.
/// Mutation caught: a read made while the gate is shut.
#[test]
fn admin_backends_while_the_gate_is_shut_reads_nothing_of_the_volume() {
    use openseat_hub::api::backends::list_with;
    use openseat_hub::api::status_reads::Role;
    use std::sync::atomic::Ordering;
    let dir = temp();
    let fakes = Fakes::new();
    // A Hub of its own: no other leg's stuck read is held here.
    let hub = Hub::build(runtime(), &fakes, config(dir.path(), false, ""), false).unwrap();
    let (lock, now) = unread::lock(dir.path());
    now.fetch_add(25_000, Ordering::SeqCst);
    let shut = unread::probe(&lock, Duration::from_secs(30), |role| match role {
        Role::Database => Some(Duration::from_secs(3600)),
        _ => None,
    });
    let began = std::time::Instant::now();
    let infos = hub.on(list_with(&hub.app, &shut)).unwrap();
    assert!(began.elapsed() < Duration::from_secs(5));
    assert!(!infos.is_empty());
    for info in &infos {
        assert_eq!(info.unknown, vec!["database".to_owned()], "{info:#?}");
        assert!(
            info.unknown_why
                .iter()
                .any(|why| why.contains("the gate of hub.lock is shut")),
            "{info:#?}"
        );
    }
}

/// [C89, C105] While the gate is open, each read of the database or of
/// the data directory is bounded: one that does not answer in time leaves
/// its part unknown with a warning that names its role, the answer does
/// not wait for the rest of the kind, and a read still waiting is not
/// begun again. Nothing is shown when everything answers.
/// Mutation caught: a read that is not bounded; a hung read that is begun
/// again for every request.
#[test]
fn admin_status_bounds_each_read_and_leaves_a_part_unknown_when_it_is_slow() {
    use openseat_hub::api::admin::status_with;
    use openseat_hub::api::status_reads::Role;
    let dir = temp();
    let fakes = Fakes::new();
    let hub = Hub::build(runtime(), &fakes, config(dir.path(), false, ""), false).unwrap();
    let token = hub.token();
    let (lock, _now) = unread::lock(dir.path());
    let limit = Duration::from_millis(150);
    let slow = unread::probe(&lock, limit, |role| match role {
        Role::Database | Role::Notes => Some(Duration::from_millis(900)),
        Role::Credentials | Role::Tools | Role::Volumes => None,
    });
    let began = std::time::Instant::now();
    let status = hub.on(status_with(&hub.app, &slow));
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
    assert!(
        !status.warnings.iter().any(|w| w.contains("hub.lock")),
        "{status:#?}"
    );
    let said: Vec<&String> = status
        .warnings
        .iter()
        .filter(|w| w.starts_with("status: "))
        .collect();
    assert_eq!(said.len(), 2, "{:#?}", status.warnings);
    assert!(
        said[0].contains("the database did not answer within 0.15 s")
            && said[0].contains("database")
            && said[0].contains("backends"),
        "{said:#?}"
    );
    assert!(
        said[1].contains("the notes the backends keep on the data directory did not answer"),
        "{said:#?}"
    );
    assert!(
        status.unknown.contains(&"database".to_owned()),
        "{status:#?}"
    );
    // The notes' read is still waiting: it is not begun a second time.
    let again = hub.on(status_with(&hub.app, &slow));
    assert!(
        again
            .warnings
            .iter()
            .any(|w| w.contains("did not answer to an earlier look that still waits")),
        "{:#?}",
        again.warnings
    );
    // Once it has ended the kind is read again, and what answers shows.
    std::thread::sleep(Duration::from_millis(1200));
    let fast = unread::probe(&lock, Duration::from_secs(30), |_| None);
    let whole = hub.on(status_with(&hub.app, &fast));
    assert!(whole.unknown.is_empty(), "{whole:#?}");
    assert!(whole.database.available);
    assert!(
        !whole.warnings.iter().any(|w| w.starts_with("status: ")),
        "{whole:#?}"
    );
    // The route answers the same, and names no part unknown.
    let answer = hub.api(&token, "GET", "/api/v1/admin/status", None);
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert!(answer.body.get("unknown").is_none(), "{}", answer.body);
}

/// [`config`] with lines of its own: `server_more` in `[server]`, and
/// `tail`, whole sections, at the end.
fn config_with(dir: &Path, server_more: &str, tail: &str) -> HubConfig {
    let text = format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8443\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
         {server_more}\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
         [[backends]]\nname = \"a\"\nkind = \"test\"\ndefault = true\n{tail}",
        dir.display()
    );
    HubConfig::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"))
}

/// [C89, C105] The sign-in check before the handler is bounded too: with
/// the database not answering and the token's cached entry past
/// `access.cache_ttl`, the request is let in on the entry as it is when
/// the database is down (`access.max_stale`) and `admin status` answers at
/// once; a token with no entry is not let in, and is refused at once and
/// not waited for. Mutation caught: an unbounded read of the token, an
/// unknown token admitted when the read does not answer.
#[test]
fn the_sign_in_check_does_not_wait_on_a_database_that_does_not_answer() {
    let dir = temp();
    let fakes = Fakes::new();
    let config = config_with(dir.path(), "", "[access]\ncache_ttl = \"1ms\"\n");
    let hub = Hub::build(runtime(), &fakes, config, false).unwrap();
    let token = hub.token();
    // The entry is made by a request that finds the database.
    let first = hub.api(&token, "GET", "/api/v1/admin/status", None);
    assert_eq!(first.status, 200, "{}", first.body);
    std::thread::sleep(Duration::from_millis(20));
    hub.app
        .auth
        .cache()
        .set_fetch_delay_for_tests(Some(Duration::from_secs(3600)));
    let began = std::time::Instant::now();
    let stale = hub.api(&token, "GET", "/api/v1/admin/status", None);
    assert!(
        began.elapsed() < Duration::from_secs(15),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(stale.status, 200, "{}", stale.body);
    // Not an entry that was good: refused, at once, as unavailable.
    let began = std::time::Instant::now();
    let unknown = hub.api(
        &format!(
            "{}{}",
            openseat_types::api::auth::TOKEN_PREFIX,
            "x".repeat(40)
        ),
        "GET",
        "/api/v1/admin/status",
        None,
    );
    assert!(
        began.elapsed() < Duration::from_secs(15),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(unknown.status, 503, "{}", unknown.body);
    hub.app.auth.cache().set_fetch_delay_for_tests(None);
}

/// [C89, C105] The database is of the volume when its file is under the
/// data directory: with `server.state_dir` elsewhere, a shut gate does not
/// stop the database from being read. Mutation caught: deciding by the kind
/// of the database alone.
#[test]
fn a_database_kept_off_the_data_directory_is_read_while_the_gate_is_shut() {
    use openseat_hub::api::admin::status_with;
    use std::sync::atomic::Ordering;
    let dir = temp();
    let state = dir.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let fakes = Fakes::new();
    let config = config_with(
        dir.path(),
        &format!("state_dir = \"{}\"", state.display()),
        "",
    );
    let hub = Hub::build(runtime(), &fakes, config, false).unwrap();
    let (lock, now) = unread::lock(dir.path());
    now.fetch_add(25_000, Ordering::SeqCst);
    let probe = unread::probe(&lock, Duration::from_secs(30), |_| None);
    let status = hub.on(status_with(&hub.app, &probe));
    assert!(
        status
            .warnings
            .iter()
            .any(|w| w.starts_with("hub.lock: PROBLEM: ")),
        "{:#?}",
        status.warnings
    );
    assert!(status.unknown.is_empty(), "{status:#?}");
    assert!(status.database.available);
    assert!(
        !status.warnings.iter().any(|w| w.starts_with("status: ")),
        "{:#?}",
        status.warnings
    );
}

/// [C89, C105] Answers asked together with reads that all answer in time
/// leave nothing unknown and hold each other up for nothing; a read whose
/// task fails is said to have failed, not to be slow. Mutation caught: a
/// kind marked busy while a read is only under way.
#[test]
fn answers_asked_together_know_everything_and_a_failed_read_is_said_failed() {
    use openseat_hub::api::admin::status_with;
    use openseat_hub::api::status_reads::Role;
    let dir = temp();
    let fakes = Fakes::new();
    let hub = Hub::build(runtime(), &fakes, config(dir.path(), false, ""), false).unwrap();
    let (lock, _now) = unread::lock(dir.path());
    let fast = unread::probe(&lock, Duration::from_secs(30), |_| {
        Some(Duration::from_millis(100))
    });
    let (one, two) =
        hub.on(async { tokio::join!(status_with(&hub.app, &fast), status_with(&hub.app, &fast)) });
    for status in [&one, &two] {
        assert!(status.unknown.is_empty(), "{status:#?}");
        assert!(
            !status.warnings.iter().any(|w| w.starts_with("status: ")),
            "{:#?}",
            status.warnings
        );
    }
    let failing = unread::probe(&lock, Duration::from_secs(30), |role| match role {
        Role::Tools => panic!("the stand-in of a read that fails"),
        _ => None,
    });
    let failed = hub.on(status_with(&hub.app, &failing));
    assert!(
        failed
            .warnings
            .iter()
            .any(|w| w.contains("reading the tools whose version is shown failed")),
        "{:#?}",
        failed.warnings
    );
    assert!(
        !failed.warnings.iter().any(|w| w.contains("did not answer")),
        "{:#?}",
        failed.warnings
    );
    assert_eq!(failed.unknown, vec!["versions.uv".to_owned()]);
}

/// [C89, C105] The reads of the database of one answer are each within their
/// own limit: one that does not answer leaves its part unknown and the parts
/// that answered are shown, the whole answer within the total. The memory
/// total comes from the dispatcher's own specs, so it shows while the
/// database does not answer at all.
/// Mutation caught: one limit over all reads; the memory read from the store.
#[test]
fn a_database_part_that_does_not_answer_leaves_the_others_shown() {
    use openseat_hub::api::admin::status_with;
    use openseat_hub::api::status_reads::Role;
    let dir = temp();
    let fakes = Fakes::new();
    let hub = Hub::build(runtime(), &fakes, config(dir.path(), false, ""), false).unwrap();
    let service_space = hub.space("sales", "fastapi", None);
    hub.deploy(
        service_space.id,
        &service(&project("sales", "fastapi"), UV_LOCK),
    )
    .unwrap();
    let (lock, _now) = unread::lock(dir.path());
    // Only the backends' part is slow: the others answer.
    let one = unread::probe_parts(
        &lock,
        Duration::from_millis(300),
        Duration::from_secs(10),
        |role, part| {
            (role == Role::Database && part == "backends").then_some(Duration::from_secs(4))
        },
    );
    let began = std::time::Instant::now();
    let status = hub.on(status_with(&hub.app, &one));
    assert!(
        began.elapsed() < Duration::from_secs(3),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(status.unknown, vec!["backends".to_owned()], "{status:#?}");
    assert!(status.database.available);
    // The memory is the dispatcher's own: shown also when the database
    // answers nothing.
    assert!(status.host_budget.instances >= 1, "{status:#?}");
    assert!(status.host_budget.memory.as_bytes() > 0, "{status:#?}");
    let all_slow = unread::probe_parts(
        &lock,
        Duration::from_millis(300),
        Duration::from_secs(10),
        |role, part| (role == Role::Database && !part.is_empty()).then_some(Duration::from_secs(4)),
    );
    let none = hub.on(status_with(&hub.app, &all_slow));
    assert!(none.unknown.contains(&"database".to_owned()), "{none:#?}");
    assert!(
        !none.unknown.contains(&"host_budget.memory".to_owned()),
        "{none:#?}"
    );
    assert_eq!(none.host_budget.memory, status.host_budget.memory);
}

/// [C89, C105] A read that ends does not clear what another's stuck read
/// counts: while a read of a kind that was cut off goes on, a fast read of
/// the kind that ends meanwhile leaves the kind busy. Mutation caught: a
/// flag that the end of any read clears.
#[test]
fn a_fast_read_ending_does_not_free_a_kind_whose_other_read_is_stuck() {
    use openseat_hub::api::admin::status_with;
    use openseat_hub::api::status_reads::Role;
    let dir = temp();
    let fakes = Fakes::new();
    let hub = Hub::build(runtime(), &fakes, config(dir.path(), false, ""), false).unwrap();
    let (lock, _now) = unread::lock(dir.path());
    // A: cut off at 150 ms, its task goes on to 1.5 s. B: begun with it, it
    // ends at 400 ms, in time for its own limit.
    let stuck = unread::probe(&lock, Duration::from_millis(150), |role| {
        (role == Role::Notes).then_some(Duration::from_millis(1500))
    });
    let fast = unread::probe(&lock, Duration::from_secs(5), |role| {
        (role == Role::Notes).then_some(Duration::from_millis(400))
    });
    let (a, b) =
        hub.on(async { tokio::join!(status_with(&hub.app, &stuck), status_with(&hub.app, &fast)) });
    assert!(a.unknown.contains(&"warnings".to_owned()), "{a:#?}");
    assert!(b.unknown.is_empty(), "{b:#?}");
    // A's task is still going: the kind is still busy after B's end.
    let after = unread::probe(&lock, Duration::from_secs(5), |_| None);
    let c = hub.on(status_with(&hub.app, &after));
    assert!(
        c.warnings
            .iter()
            .any(|w| w.contains("did not answer to an earlier look that still waits")),
        "{:#?}",
        c.warnings
    );
}

// ----- a first deployment and the visibility of its project file (AC-18)

/// A deployment of `files` to `space` by `user`: how it ended and its log.
fn deploy_as(
    hub: &Hub,
    user: UserId,
    space: SpaceId,
    files: &[(&str, &str)],
) -> (openseat_store::model::DeploymentState, String) {
    hub.on(async {
        let bundle = hub
            .app
            .deployer
            .bundles()
            .store_archive(space, &archive(files), hub.app.now())
            .await
            .unwrap()
            .bundle
            .id;
        let begun = hub
            .app
            .deployer
            .create_deployment(space, bundle, user, false)
            .await
            .unwrap();
        let ended = hub.app.deployer.wait_deployment(begun.id).await.unwrap();
        let log = hub
            .app
            .deployer
            .logs()
            .read_page(ended.id, 0, 1 << 20)
            .await
            .unwrap();
        (ended.state, format!("{log:?}"))
    })
}

/// A first deployment applies the project file's visibility only for a
/// deployer who may give the viewer role to everyone, as `PUT /access`
/// asks: another keeps the space as it is, and is told so; the deployment
/// goes on.
#[test]
fn a_first_deployment_opens_a_space_only_for_a_deployer_who_may_give_the_viewer_role() {
    use openseat_store::model::DeploymentState;
    use openseat_store::model::{AccessRule, Principal, SpaceRole};
    use openseat_store::repo::{AccessRepo, UserRepo};
    use openseat_types::project::Visibility;
    let dir = temp();
    let fakes = Fakes::new();
    let hub = Hub::start(dir.path(), &fakes, false, "");
    let token = hub.token();
    let mut ids = Vec::new();
    for name in ["dev", "coll"] {
        let made = hub.api(
            &token,
            "POST",
            "/api/v1/users",
            Some(serde_json::json!({"name": name, "role": "publisher"})),
        );
        assert_eq!(made.status, 201, "{:?}", made.body);
        ids.push(
            hub.on(hub.app.store.user_by_name(name))
                .unwrap()
                .unwrap()
                .id,
        );
    }
    // A role that deploys and opens, but does not read runs: it does not
    // hold what the viewer role holds.
    let made = hub.api(
        &token,
        "POST",
        "/api/v1/roles",
        Some(serde_json::json!({
            "kind": "space", "name": "deployer",
            "permissions": ["space.deploy", "space.open"]
        })),
    );
    assert_eq!(made.status, 201, "{:?}", made.body);
    let deployer = SpaceRole::parse(made.body["key"].as_str().unwrap()).unwrap();
    let narrow = hub.space("svc-a", "fastapi", None);
    let wide = hub.space("svc-b", "fastapi", None);
    for (space, user, role) in [
        (&narrow, ids[0], deployer),
        (&wide, ids[1], SpaceRole::Collaborator),
    ] {
        hub.on(hub.app.store.put_access_rule(&AccessRule {
            created_at: 0,
            space_id: space.id,
            principal: Principal::User(user),
            role,
            galaxy_bound: false,
        }))
        .unwrap();
    }
    let open = |name: &str| {
        format!(
            "{}\n[access]\nvisibility = \"all_users\"\n",
            project(name, "fastapi")
        )
    };
    let visibility = |id| hub.on(hub.app.store.space(id)).unwrap().unwrap().visibility;

    let text = open("svc-a");
    let (state, log) = deploy_as(&hub, ids[0], narrow.id, &service(&text, UV_LOCK));
    assert_eq!(state, DeploymentState::Succeeded, "{log}");
    assert_eq!(visibility(narrow.id), Visibility::Private);
    assert!(log.contains("may not open the space"), "{log}");
    assert!(log.contains("under Access"), "{log}");

    // A collaborator holds the viewer role's permissions: it opens the space.
    let text = open("svc-b");
    let (state, log) = deploy_as(&hub, ids[1], wide.id, &service(&text, UV_LOCK));
    assert_eq!(state, DeploymentState::Succeeded, "{log}");
    assert_eq!(visibility(wide.id), Visibility::AllUsers);
    assert!(!log.contains("may not open the space"), "{log}");
    hub.stop();
}

/// The token `openseat login` would give the account `name`: it replaces the
/// one-time password of a new account.
fn login_of(hub: &Hub, name: &str, otp: Option<&str>) -> String {
    let password = "a password of the test";
    hub.on(async {
        let client: std::net::IpAddr = [127, 0, 0, 1].into();
        let mut request = openseat_types::api::auth::TokenRequest {
            username: name.to_owned(),
            password: otp.unwrap_or(password).to_owned(),
            label: "test".to_owned(),
            admin: false,
            provider: None,
        };
        if otp.is_some() {
            let refused = hub
                .app
                .auth
                .exchange_password(&request, client)
                .await
                .unwrap_err();
            let change: openseat_types::api::auth::PasswordChangeRequired =
                serde_json::from_value(refused.detail.unwrap()).unwrap();
            hub.app
                .auth
                .change_password_with_token(&change.change_token, password, Some(client))
                .await
                .unwrap();
            request.password = password.to_owned();
        }
        hub.app
            .auth
            .exchange_password(&request, client)
            .await
            .unwrap()
            .token
    })
}

/// A first deployment applies the project file's visibility only when its
/// credential covers `space.access.manage` and all the role `viewer` holds in
/// the space, as `PUT /access` asks, and `follow` on a space never deployed
/// asks the same (design AC6, D10).
#[test]
fn a_deploy_entry_does_not_open_a_space_by_its_project_file() {
    use openseat_store::model::DeploymentState;
    use openseat_store::repo::{TokenRepo, UserRepo};
    use openseat_types::project::Visibility;
    let dir = temp();
    let fakes = Fakes::new();
    let hub = Hub::start(dir.path(), &fakes, false, "");
    let admin = hub.token();
    let made = hub.api(
        &admin,
        "POST",
        "/api/v1/users",
        Some(serde_json::json!({"name": "pub-owner", "role": "publisher"})),
    );
    assert_eq!(made.status, 201, "{:?}", made.body);
    let otp = made.body["one_time_password"].as_str().unwrap().to_owned();
    let owner = hub
        .on(hub.app.store.user_by_name("pub-owner"))
        .unwrap()
        .unwrap()
        .id;
    let login = login_of(&hub, "pub-owner", Some(&otp));
    let visibility = |id| hub.on(hub.app.store.space(id)).unwrap().unwrap().visibility;

    let cases: [(&str, &[&str], Visibility); 4] = [
        ("first-x", &["space.deploy:first-x"], Visibility::Private),
        (
            "second-x",
            &["space.deploy:second-x", "space.access.manage:second-x"],
            Visibility::Private,
        ),
        (
            "fourth-x",
            &[
                "space.deploy:fourth-x",
                "space.access.manage:fourth-x",
                "space.runs.read:fourth-x",
            ],
            Visibility::AllUsers,
        ),
        ("third-x", &["deploy:third-x"], Visibility::AllUsers),
    ];
    for (name, entries, expected) in cases {
        let made = hub.api(
            &login,
            "POST",
            "/api/v1/spaces",
            Some(serde_json::json!({"name": name, "type": "fastapi"})),
        );
        assert_eq!(made.status, 201, "{:?}", made.body);
        let space = hub
            .on(hub.app.store.space_by_name(name))
            .unwrap()
            .unwrap()
            .id;
        let token = hub.api(
            &login,
            "POST",
            "/api/v1/tokens",
            Some(serde_json::json!({"label": "ci", "scopes": entries})),
        );
        assert_eq!(token.status, 201, "{:?}", token.body);
        let token = token.body["value"].as_str().unwrap().to_owned();
        let text = format!(
            "{}\n[access]\nvisibility = \"all_users\"\n",
            project(name, "fastapi")
        );
        let bundle = hub.on(async {
            hub.app
                .deployer
                .bundles()
                .store_archive(space, &archive(&service(&text, UV_LOCK)), hub.app.now())
                .await
                .unwrap()
                .bundle
                .id
        });
        let begun = hub.api(
            &token,
            "POST",
            &format!("/api/v1/spaces/{name}/deployments"),
            Some(serde_json::json!({"bundle_id": bundle})),
        );
        assert_eq!(begun.status, 202, "{name}: {:?}", begun.body);
        let id = begun.body["id"].as_str().unwrap().parse().unwrap();
        let (state, log) = hub.on(async {
            let ended = hub.app.deployer.wait_deployment(id).await.unwrap();
            let log = hub
                .app
                .deployer
                .logs()
                .read_page(ended.id, 0, 1 << 20)
                .await
                .unwrap();
            (ended.state, format!("{log:?}"))
        });
        assert_eq!(state, DeploymentState::Succeeded, "{name}: {log}");
        assert_eq!(visibility(space), expected, "{name}");
        assert_eq!(
            log.contains("may not open the space"),
            expected == Visibility::Private,
            "{name}: {log}"
        );
    }

    // `follow` on a space never deployed. A token of entries is never a
    // sign-in in person, so the stored entries of a login token are
    // replaced to stand for one.
    let made = hub.api(
        &login,
        "POST",
        "/api/v1/spaces",
        Some(serde_json::json!({"name": "empty-y", "type": "fastapi"})),
    );
    assert_eq!(made.status, 201, "{:?}", made.body);
    let source = serde_json::json!({
        "integration": "no-such", "repository": "a/b", "ref": "main", "path": "",
        "follow": true,
    });
    let cases: [(&[&str], &str); 4] = [
        (&["space.deploy:empty-y"], "auth.forbidden"),
        (
            &["space.deploy:empty-y", "space.access.manage:empty-y"],
            "auth.forbidden",
        ),
        (
            &[
                "space.deploy:empty-y",
                "space.access.manage:empty-y",
                "space.runs.read:empty-y",
            ],
            "integration.not_found",
        ),
        (&["deploy:empty-y"], "integration.not_found"),
    ];
    for (entries, code) in cases {
        let value = login_of(&hub, "pub-owner", None);
        hub.on(async {
            let tokens = hub.app.store.list_tokens(Some(owner)).await.unwrap();
            let newest = tokens.iter().max_by_key(|t| (t.created_at, t.id)).unwrap();
            openseat_store::testing_roles::write_token_scopes(&hub.app.store, newest.id, entries)
                .await
                .unwrap();
        });
        let answer = hub.api(
            &value,
            "PUT",
            "/api/v1/spaces/empty-y/source",
            Some(source.clone()),
        );
        assert_eq!(
            answer.code.as_deref(),
            Some(code),
            "{entries:?}: {:?}",
            answer.body
        );
        if code == "auth.forbidden" {
            let message = answer.body["message"].as_str().unwrap_or_default();
            assert!(message.contains("deploy the space once first"), "{message}");
        }
    }
}

/// Volumes are looked after only when what runs was adopted, on every
/// backend: before that a volume looks unused while its application runs. A
/// backend that does not list at the start holds it back until it does.
#[test]
fn volumes_are_looked_after_only_when_every_backend_is_adopted() {
    use std::sync::atomic::Ordering;
    let dir = temp();
    let fakes = Fakes::new();
    let error = openseat_types::Error::new(
        openseat_types::ErrorCode::InstanceLost,
        "the runtime does not answer",
    );
    fakes.b.fail_list(Some(error));
    let hub = Hub::start(dir.path(), &fakes, true, "");
    assert_eq!(hub.app.dispatcher.held_backends(), ["b"]);
    let looks = || hub.app.looks_after_volumes.load(Ordering::SeqCst);
    assert!(!looks(), "what runs on `b` is not known");
    fakes.b.fail_list(None);
    let began = std::time::Instant::now();
    while !looks() {
        assert!(began.elapsed() < Duration::from_secs(60), "never begun");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(hub.app.dispatcher.held_backends().is_empty());
    drop(hub);

    // Every backend lists: it begins with the start.
    let dir = temp();
    let hub = Hub::start(dir.path(), &Fakes::new(), true, "");
    assert!(hub.app.looks_after_volumes.load(Ordering::SeqCst));
}
