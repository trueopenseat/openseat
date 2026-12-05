//! A database of stage 3d under the Hub of stage 4 (C48, C60): the rows
//! of before are given to a backend before anything reads one, and
//! nothing that runs is stopped.

use flate2::Compression;
use flate2::write::GzEncoder;
use openseat_dispatch::Request;
use openseat_exec::env::{ResolveRequest, Resolved};
use openseat_exec::fake::{Call, FakeBackend, RunBehaviour};
use openseat_exec::set::KindBackend;
use openseat_exec::{BoxFuture, EnvKind, EnvironmentSpec, Environments, Interpreter, LogSink};
use openseat_hub::backend_records;
use openseat_hub::state::App;
use openseat_hub::{listener, startup};
use openseat_store::repo::{BackendRepo, EventRepo, SpaceRepo, UserRepo};
use openseat_store::sqlite::SqliteStore;
use openseat_types::config::HubConfig;
use openseat_types::error::Result;
use openseat_types::id::{BuildId, SpaceId, UserId};
use openseat_types::plan::EnvironmentPlan;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Plans an environment keyed by the lockfile.
struct Planner;

impl Environments for Planner {
    fn plan(
        &self,
        _plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
    ) -> Result<EnvironmentSpec> {
        let lockfile = bundle_dir.join("uv.lock");
        let text = std::fs::read(&lockfile).unwrap_or_default();
        let part = format!("{:016x}", text.len() as u64 * 7919 + 17);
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

const BASE: &str = "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8443\"\n\
     data_dir = \"{dir}/data\"\nkeys_dir = \"{dir}/keys\"\nallow_insecure_cookies = true\n\
     [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
     [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n";

/// The configuration with `backends` as its `[[backends]]` entries.
fn config(dir: &Path, backends: &str) -> HubConfig {
    let text = format!(
        "{}{backends}",
        BASE.replace("{dir}", &dir.display().to_string())
    );
    HubConfig::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"))
}

const ON_A: &str = "[[backends]]\nname = \"a\"\nkind = \"test\"\ndefault = true\n";

struct Hub {
    runtime: tokio::runtime::Runtime,
    app: Arc<App>,
    user: UserId,
}

impl Hub {
    fn start(dir: &Path, fake: &FakeBackend) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        listener::install_crypto_provider();
        let (app, user) = runtime.block_on(async {
            let app = startup::build_with_backends(
                config(dir, ON_A),
                None,
                Arc::new(openseat_auth::SystemClock),
                openseat_hub::eval_child::Checker::new(env!("CARGO_BIN_EXE_openseat-hub")),
                Arc::new(openseat_dispatch::SystemClock::new()),
                vec![(
                    "a".to_owned(),
                    Arc::new(fake.clone()) as Arc<dyn KindBackend>,
                )],
            )
            .await
            .unwrap_or_else(|e| panic!("{e}"));
            startup::recover(&app).await.unwrap();
            let user = match app.store.user_by_name("admin").await.unwrap() {
                Some(user) => user.id,
                None => app.auth.init_admin("admin", None).await.unwrap().user.id,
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

    fn deploy(&self, name: &str, content_type: &str, files: &[(&str, &str)]) -> SpaceId {
        self.on(async {
            let space = self
                .app
                .deployer
                .ensure_space(&name.parse().unwrap(), content_type, None, None, self.user)
                .await
                .unwrap()
                .0;
            let bundle = self
                .app
                .deployer
                .bundles()
                .store_archive(space.id, &archive(files), self.app.now())
                .await
                .unwrap()
                .bundle
                .id;
            let begun = self
                .app
                .deployer
                .create_deployment(space.id, bundle, self.user, false)
                .await
                .unwrap();
            self.app.deployer.wait_deployment(begun.id).await.unwrap();
            space.id
        })
    }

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

    /// The `backend.assigned` events, as (backend, spaces).
    fn assigned(&self) -> Vec<(String, u64)> {
        self.on(self.app.events.flush());
        assigned_in(&self.app.store, &self.runtime)
    }
}

fn assigned_in(store: &SqliteStore, runtime: &tokio::runtime::Runtime) -> Vec<(String, u64)> {
    runtime
        .block_on(store.list_events(None, None, 500))
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "backend.assigned")
        .map(|e| {
            (
                e.detail["backend"].as_str().unwrap_or_default().to_owned(),
                e.detail["spaces"].as_u64().unwrap_or_default(),
            )
        })
        .collect()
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

fn temp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("osu")
        .tempdir_in("/tmp")
        .unwrap()
}

/// What stays put across the upgrade: the environments' keys, and each
/// version's environment.
const KEPT: &str = "SELECT 'environment ' || key FROM environments
    UNION ALL SELECT 'version ' || id || ' ' || IFNULL(environment_id, '-') FROM versions
    ORDER BY 1";

/// Makes the database look as migration 17 leaves a database of stage 3d:
/// no backend recorded anywhere. Returns what must stay as it is.
fn as_stage_3d(dir: &Path) -> Vec<String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let path = dir.join("data").join("hub.db");
        let options = sqlx::sqlite::SqliteConnectOptions::new().filename(&path);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        sqlx::raw_sql(
            "UPDATE spaces SET backend = NULL;
             UPDATE versions SET backend = NULL;
             UPDATE environments SET backend = NULL;
             UPDATE space_hub SET approved_backend = NULL;
             DELETE FROM backends;
             DELETE FROM protection_checks;",
        )
        .execute(&pool)
        .await
        .unwrap();
        let kept: Vec<String> = sqlx::query_scalar(KEPT).fetch_all(&pool).await.unwrap();
        pool.close().await;
        kept
    })
}

fn kept(dir: &Path) -> Vec<String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let path = dir.join("data").join("hub.db");
        let options = sqlx::sqlite::SqliteConnectOptions::new().filename(&path);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        let kept: Vec<String> = sqlx::query_scalar(KEPT).fetch_all(&pool).await.unwrap();
        pool.close().await;
        kept
    })
}

/// Spaces of stage 3d on one fake: a service with a running instance, a
/// job with a run under way, and a space whose only deployment failed.
struct Before {
    svc: SpaceId,
    job: SpaceId,
    broken: SpaceId,
    run: openseat_types::id::RunId,
    kept: Vec<String>,
}

fn before(dir: &Path, fake: &FakeBackend) -> Before {
    let hub = Hub::start(dir, fake);
    let svc = hub.deploy(
        "svc",
        "fastapi",
        &[
            ("openseat.toml", &project("svc", "fastapi")),
            ("main.py", "app = None\n"),
            ("uv.lock", UV_LOCK),
        ],
    );
    let job = hub.deploy(
        "job",
        "script-bash",
        &[
            ("openseat.toml", &project("job", "script-bash")),
            ("main.sh", "echo hello\n"),
        ],
    );
    // Its project file names a backend the Hub does not have: refused
    // before a backend is chosen, so its only deployment failed.
    let broken = hub.deploy(
        "broken",
        "script-bash",
        &[
            (
                "openseat.toml",
                &format!(
                    "{}\n[backend]\nname = \"nowhere\"\n",
                    project("broken", "script-bash")
                ),
            ),
            ("main.sh", "echo hello\n"),
        ],
    );
    assert!(
        hub.on(hub.app.store.space(broken))
            .unwrap()
            .unwrap()
            .active_version_id
            .is_none()
    );
    hub.until("an instance of `svc`", |hub| {
        hub.on(hub.app.dispatcher.acquire(svc, Request::page()))
            .lease()
            .is_some()
    });
    fake.set_run_behaviour(RunBehaviour::Hangs);
    let run = hub
        .on(hub.app.deployer.request_run(job, Some(hub.user)))
        .unwrap()
        .id;
    hub.until("the run to start", |_| fake.running_runs().contains(&run));
    hub.stop();
    let kept = as_stage_3d(dir);
    Before {
        svc,
        job,
        broken,
        run,
        kept,
    }
}

/// [4.1-C] A database of stage 3d, with a running instance and a run under
/// way that the backend lists, started on the Hub of stage 4 whose default
/// is of the kind earlier stages ran on: nothing is stopped, every space
/// with a deployment, every version and every environment are on the
/// default before adoption and the runner's recovery read them, the
/// instance is adopted and the run goes on. `backend.assigned` is recorded
/// once, and not at the next start (C60; F2 of the review of 4.1-B).
#[test]
fn an_upgraded_database_is_assigned_before_anything_reads_a_backend() {
    let dir = temp();
    let fake = FakeBackend::new();
    fake.set_environments(Arc::new(Planner));
    let was = before(dir.path(), &fake);
    fake.clear_calls();

    let hub = Hub::start(dir.path(), &fake);
    for call in fake.calls() {
        assert!(
            !matches!(
                call,
                Call::Stop { .. }
                    | Call::StopRun { .. }
                    | Call::FinishRun { .. }
                    | Call::RemoveRun { .. }
                    | Call::RemoveSpace { .. }
                    | Call::Start { .. }
            ),
            "nothing is stopped or started again: {call:?}"
        );
    }
    for space in [was.svc, was.job, was.broken] {
        assert_eq!(
            hub.on(hub.app.store.space_backend(space))
                .unwrap()
                .as_deref(),
            Some("a")
        );
    }
    let active = hub
        .on(hub.app.store.space(was.svc))
        .unwrap()
        .unwrap()
        .active_version_id
        .unwrap();
    assert_eq!(
        hub.on(hub.app.store.version_backend(active))
            .unwrap()
            .as_deref(),
        Some("a")
    );
    // The instance was adopted: it serves without a new start.
    let status = hub.app.dispatcher.status(was.svc).expect("adopted");
    assert!(
        status.instances.iter().any(|i| !i.state.is_terminal()),
        "{status:?}"
    );
    assert!(
        hub.on(hub.app.dispatcher.acquire(was.svc, Request::page()))
            .lease()
            .is_some()
    );
    assert!(!has_start(&fake));
    // The run goes on.
    assert!(fake.running_runs().contains(&was.run));
    assert!(
        !hub.on(hub.app.deployer.run(was.run))
            .unwrap()
            .state
            .is_terminal()
    );
    assert_eq!(hub.assigned(), vec![("a".to_owned(), 3)]);
    hub.stop();
    assert_eq!(kept(dir.path()), was.kept, "keys and environments kept");

    let hub = Hub::start(dir.path(), &fake);
    assert_eq!(hub.assigned(), vec![("a".to_owned(), 3)], "once only");
    hub.stop();
}

fn has_start(fake: &FakeBackend) -> bool {
    fake.calls().iter().any(|c| matches!(c, Call::Start { .. }))
}

/// Opens the store of `dir` as a start does, without a Hub.
fn open(dir: &Path, runtime: &tokio::runtime::Runtime) -> SqliteStore {
    runtime
        .block_on(SqliteStore::open(&dir.join("data").join("hub.db"), 1))
        .unwrap()
}

/// [4.1-C] The same database under a configuration without
/// `[[backends]]`: everything is on `default`, once. Under one whose one
/// entry is `systemd` named `main`: everything is on `main`. And `main`
/// beside a database whose spaces are on `default` is named as a rename.
#[test]
fn without_backends_or_with_one_systemd_entry_the_rows_go_to_it() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for (entries, name) in [
        ("", "default"),
        (
            "[[backends]]\nname = \"main\"\nkind = \"systemd\"\ndefault = true\n",
            "main",
        ),
    ] {
        let dir = temp();
        let fake = FakeBackend::new();
        fake.set_environments(Arc::new(Planner));
        let was = before(dir.path(), &fake);
        let config = config(dir.path(), entries);
        let configured = [(name.to_owned(), "systemd".to_owned())];
        let store = open(dir.path(), &runtime);
        let lines = runtime
            .block_on(backend_records::at_start(&store, &config, &configured, 2))
            .unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.contains(&format!("on the default backend `{name}`"))),
            "{lines:?}"
        );
        for space in [was.svc, was.job, was.broken] {
            assert_eq!(
                runtime
                    .block_on(store.space_backend(space))
                    .unwrap()
                    .as_deref(),
                Some(name)
            );
        }
        // At the next start: nothing more.
        let lines = runtime
            .block_on(backend_records::at_start(&store, &config, &configured, 3))
            .unwrap();
        assert!(lines.is_empty(), "{lines:?}");
        assert_eq!(assigned_in(&store, &runtime), vec![(name.to_owned(), 3)]);
        if name == "default" {
            // The single entry renamed: its spaces are named, and so is
            // the way back.
            let renamed = config_main(dir.path());
            let lines = runtime
                .block_on(backend_records::at_start(
                    &store,
                    &renamed,
                    &[("main".to_owned(), "systemd".to_owned())],
                    4,
                ))
                .unwrap();
            assert!(
                lines.iter().any(|l| l
                    .contains("`default` is not in `[[backends]]`, and 3 space(s)")
                    && l.contains("If `main` is `default` renamed")),
                "{lines:?}"
            );
        }
        runtime.block_on(store.close());
        assert_eq!(kept(dir.path()), was.kept);
    }
}

fn config_main(dir: &Path) -> HubConfig {
    config(
        dir,
        "[[backends]]\nname = \"main\"\nkind = \"systemd\"\ndefault = true\n",
    )
}

/// [4.1-C] The same database under a configuration whose default is a
/// `process` entry named `testing`: the start is refused, naming
/// `openseat-hub backend assign`; after `openseat-hub backend assign
/// testing` the start goes on and the spaces are on `testing`, with the
/// same environment keys (C63). The command then refuses to assign again.
#[test]
fn a_default_of_another_kind_waits_for_backend_assign() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let dir = temp();
    let fake = FakeBackend::new();
    fake.set_environments(Arc::new(Planner));
    let was = before(dir.path(), &fake);
    let config = config(
        dir.path(),
        "[[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n",
    );
    let configured = [("testing".to_owned(), "process".to_owned())];
    let store = open(dir.path(), &runtime);
    let refused = runtime
        .block_on(backend_records::at_start(&store, &config, &configured, 2))
        .unwrap_err();
    assert!(
        refused.contains("openseat-hub backend assign testing"),
        "{refused}"
    );
    // Refused before anything is recorded: the next start is again the
    // first.
    assert!(runtime.block_on(store.backends()).unwrap().is_empty());
    runtime.block_on(store.close());
    drop(store);

    let refused = runtime
        .block_on(backend_records::assign_offline(&config, "elsewhere"))
        .unwrap_err();
    assert!(refused.contains("`elsewhere`"), "{refused}");
    let said = runtime
        .block_on(backend_records::assign_offline(&config, "testing"))
        .unwrap();
    assert!(said.contains("3 space(s)"), "{said}");

    let store = open(dir.path(), &runtime);
    runtime
        .block_on(backend_records::at_start(&store, &config, &configured, 3))
        .unwrap();
    for space in [was.svc, was.job, was.broken] {
        assert_eq!(
            runtime
                .block_on(store.space_backend(space))
                .unwrap()
                .as_deref(),
            Some("testing")
        );
    }
    assert_eq!(
        assigned_in(&store, &runtime),
        vec![("testing".to_owned(), 3)]
    );
    runtime.block_on(store.close());
    drop(store);
    assert_eq!(kept(dir.path()), was.kept);
    let refused = runtime
        .block_on(backend_records::assign_offline(&config, "testing"))
        .unwrap_err();
    assert!(refused.contains("records backends already"), "{refused}");
}
