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
use openseat_store::repo::{BackendRepo, EnvironmentRepo, SpaceRepo, UserRepo};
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
        })
    }

    fn platform_changed(&self, _key: &str) -> Option<bool> {
        Some(false)
    }

    fn remove(&self, _key: &str) -> Result<()> {
        Ok(())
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
}

impl Hub {
    fn start(dir: &Path, fakes: &Fakes, with_b: bool, b_more: &str) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        listener::install_crypto_provider();
        let mut given: Vec<(String, Arc<dyn KindBackend>)> =
            vec![("a".to_owned(), Arc::new(fakes.a.clone()))];
        if with_b {
            given.push(("b".to_owned(), Arc::new(fakes.b.clone())));
        }
        let (app, user) = runtime.block_on(async {
            let app = startup::build_with_backends(
                config(dir, with_b, b_more),
                None,
                Arc::new(openseat_auth::SystemClock),
                openseat_hub::eval_child::Checker::new(env!("CARGO_BIN_EXE_openseat-hub")),
                Arc::new(openseat_dispatch::SystemClock::new()),
                given,
            )
            .await
            .unwrap();
            startup::recover(&app).await.unwrap();
            let user = match app.store.user_by_name("admin").await.unwrap() {
                Some(user) => user.id,
                None => {
                    app.auth.init_admin("admin", None).await.unwrap();
                    app.store.user_by_name("admin").await.unwrap().unwrap().id
                }
            };
            (app, user)
        });
        Self { runtime, app, user }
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
    let (name, missing) = hub.app.missing_protections(&on_b).unwrap();
    assert_eq!(
        (name.as_str(), missing),
        ("b", vec![openseat_types::config::Protection::FsIsolation])
    );
    let (name, missing) = hub.app.missing_protections(&on_a).unwrap();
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
    let (got, message) = hub.deploy(service.id, &service_files_again()).unwrap_err();
    assert_eq!(got, code, "a deployment: {message}");
    let (got, message) = hub
        .deploy(job.id, &script(&project("job", "script-bash")))
        .unwrap_err();
    assert_eq!(got, code, "a deployment of a job: {message}");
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
    let missing = hub.app.missing_protections(service);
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
