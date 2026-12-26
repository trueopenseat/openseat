//! One deployment for real: the `process` backend, the real uv, the real
//! package index, and a FastAPI application answering on its Unix socket.
//!
//! Needs uv on the `PATH`, Python at `/usr/local/bin/python3` and a
//! network that reaches `pypi.org` and `files.pythonhosted.org`.

mod common;

use common::{PYTHON, archive, build_settings, config, python_version};
use openseat_content::Registry;
use openseat_deploy::{Counters, Deployer, Parts, StoreRecords};
use openseat_dispatch::{DispatchOptions, Dispatcher, InstanceState, SystemClock};
use openseat_exec::conformance::http_get;
use openseat_exec::process::ProcessBackend;
use openseat_exec::set::{Backends, Named};
use openseat_exec::{Backend, InstanceRef};
use openseat_secrets::Keys;
use openseat_store::HubStore;
use openseat_store::model::{DeploymentState, ServerRole, User};
use openseat_store::repo::{DeploymentRepo, EnvironmentRepo, EventRepo, SpaceRepo, UserRepo};
use openseat_store::sqlite::EventWriter;
use openseat_types::api::Phase;
use openseat_types::api::rebuilds::{RebuildRequest, RebuildSpaceState, RebuildState};
use openseat_types::error::ErrorCode;
use openseat_types::id::{InstanceId, SpaceId, UserId};
use openseat_types::paths::Layout;
use std::sync::Arc;
use std::time::{Duration, Instant};

const PROJECT: &str = include_str!("fixtures/fastapi/openseat.toml");
const MAIN_PY: &str = include_str!("fixtures/fastapi/main.py");
const UV_LOCK: &str = include_str!("fixtures/fastapi/uv.lock");

struct Real {
    backend: ProcessBackend,
    store: Arc<HubStore>,
    events: EventWriter,
    dispatcher: Dispatcher,
    deployer: Deployer<HubStore>,
    user: UserId,
    admin: UserId,
    layout: Layout,
}

impl Real {
    fn ready(&self, space: SpaceId) -> Vec<InstanceId> {
        self.dispatcher
            .status(space)
            .map(|status| status.instances)
            .unwrap_or_default()
            .into_iter()
            .filter(|i| i.state == InstanceState::Ready)
            .map(|i| i.id)
            .collect()
    }

    async fn get(&self, instance: &InstanceId) -> serde_json::Value {
        let (status, body) = http_get(&self.backend, &InstanceRef::new(instance.clone()), "/")
            .await
            .unwrap();
        assert_eq!(status, 200, "{body}");
        serde_json::from_str(&body).unwrap()
    }

    async fn deploy(
        &self,
        space: SpaceId,
        files: &[(&str, &str)],
    ) -> openseat_store::model::Deployment {
        let bundle = self
            .deployer
            .bundles()
            .store_archive(space, &archive(files), 0)
            .await
            .unwrap()
            .bundle;
        let begun = self
            .deployer
            .create_deployment(space, bundle.id, self.user, false)
            .await
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(600),
            self.deployer.wait_deployment(begun.id),
        )
        .await
        .expect("the deployment ends")
        .unwrap()
    }
}

async fn scenario(real: Arc<Real>) {
    let (space, created) = real
        .deployer
        .ensure_space(
            &"fixture-api".parse().unwrap(),
            "fastapi",
            None,
            None,
            real.user,
        )
        .await
        .unwrap();
    assert!(created);
    let builder = real.backend.env_builder();

    // The first version: the environment is built from the lockfile.
    let first = real
        .deploy(
            space.id,
            &[
                ("openseat.toml", PROJECT),
                ("main.py", MAIN_PY),
                ("uv.lock", UV_LOCK),
            ],
        )
        .await;
    let log: Vec<String> = real
        .deployer
        .logs()
        .read(first.id, 0)
        .iter()
        .map(|record| record.to_frame().data)
        .collect();
    assert_eq!(
        first.state,
        DeploymentState::Succeeded,
        "{:?}\n{}",
        real.deployer.deployment_error(&first),
        log.join("\n")
    );
    assert_eq!(builder.builds_run(), 1);
    assert_eq!(
        Counters::get(&real.deployer.counters().environments_built),
        1
    );
    // The build's own output is in the deployment's log.
    assert!(
        log.iter().any(|line| line.contains("building environment")),
        "{log:?}"
    );

    let ready = real.ready(space.id);
    assert_eq!(ready.len(), 1);
    let first_instance = ready[0].clone();
    // Through the backend, to the instance's Unix socket.
    let answer = real.get(&first_instance).await;
    assert_eq!(answer["fixture"], "fastapi");
    assert_eq!(answer["version"], "1");
    assert_eq!(answer["greeting"], "hello");

    // The second version: new settings, the same lockfile. Nothing is
    // built, and the first version's instance is drained and stopped.
    let second_project = format!("{PROJECT}\n[launch]\nenv = {{ GREETING = \"again\" }}\n");
    let second = real
        .deploy(
            space.id,
            &[
                ("openseat.toml", &second_project),
                ("main.py", MAIN_PY),
                ("uv.lock", UV_LOCK),
            ],
        )
        .await;
    assert_eq!(
        second.state,
        DeploymentState::Succeeded,
        "{:?}",
        real.deployer.deployment_error(&second)
    );
    assert_eq!(builder.builds_run(), 1);
    assert_eq!(
        Counters::get(&real.deployer.counters().environments_reused),
        1
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let listed = real.backend.list().await.unwrap();
        if !listed
            .iter()
            .any(|l| l.instance.instance_id == first_instance)
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the first version's instance was not stopped"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let ready = real.ready(space.id);
    assert_eq!(ready.len(), 1);
    let second_instance = ready[0].clone();
    assert_ne!(second_instance, first_instance);
    let answer = real.get(&second_instance).await;
    assert_eq!(answer["version"], "2");
    assert_eq!(answer["greeting"], "again");
    let space_row = real.store.space(space.id).await.unwrap().unwrap();
    assert_eq!(space_row.active_version_id, second.version_id);

    // A third version that cannot start: the deployment fails in its
    // start phase with the application's own last words, and the second
    // version still answers.
    let broken = "raise RuntimeError('the fixture is broken on purpose')\n";
    let third = real
        .deploy(
            space.id,
            &[
                ("openseat.toml", &second_project),
                ("main.py", broken),
                ("uv.lock", UV_LOCK),
            ],
        )
        .await;
    assert_eq!(third.state, DeploymentState::Failed);
    assert_eq!(third.error_code, Some(ErrorCode::InstanceExitedAtStart));
    let error = real.deployer.deployment_error(&third).unwrap();
    assert_eq!(error.phase, Some(Phase::Start));
    assert!(
        error
            .log_tail
            .iter()
            .any(|line| line.contains("the fixture is broken on purpose")),
        "{:?}",
        error.log_tail
    );
    assert_eq!(real.ready(space.id), vec![second_instance.clone()]);
    assert_eq!(real.get(&second_instance).await["version"], "2");
    let space_row = real.store.space(space.id).await.unwrap().unwrap();
    assert_eq!(space_row.active_version_id, second.version_id);
    assert_eq!(real.store.list_versions(space.id).await.unwrap().len(), 2);
    // The event log lists the failure with the same code.
    real.events.flush().await;
    let events = real
        .store
        .list_events(Some(space.id), None, 100)
        .await
        .unwrap();
    assert!(events.iter().any(|event| {
        event.kind == "deployment.failed" && event.reason == Some(ErrorCode::InstanceExitedAtStart)
    }));

    // The host "was upgraded": the record of the second version's
    // environment names another platform. A rebuild builds the
    // environment again for this host's, and the space serves from it.
    let environment = real
        .store
        .version(second.version_id.unwrap())
        .await
        .unwrap()
        .unwrap()
        .environment_id
        .unwrap();
    let key = real
        .store
        .environment(environment)
        .await
        .unwrap()
        .unwrap()
        .key;
    let tree_of = async || {
        real.store
            .environment_claim(environment)
            .await
            .unwrap()
            .map_or_else(|| key.clone(), |claim| claim.tree_name(&key))
    };
    let old_tree = tree_of().await;
    record_another_platform(&real.layout.environment(&old_tree));
    assert!(real.deployer.platform_changed(space.id).await.unwrap());
    let rebuild = || async {
        let started = real
            .deployer
            .start_rebuild(
                real.admin,
                RebuildRequest {
                    spaces: vec!["fixture-api".parse().unwrap()],
                    ..RebuildRequest::default()
                },
                &|_| true,
                &|_| true,
                &|_| true,
            )
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(600);
        loop {
            let rebuild = real.deployer.rebuild(started.id).await.unwrap().unwrap();
            if rebuild.state != RebuildState::Running {
                break rebuild;
            }
            assert!(Instant::now() < deadline, "the rebuild did not end");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    // The second version still serves from the old tree. The rebuild
    // builds a new tree beside it, under a new claim, and does not build
    // under the instance (C97).
    assert_eq!(real.get(&real.ready(space.id)[0]).await["version"], "2");
    let rebuilt = rebuild().await;
    assert_eq!(
        rebuilt.spaces[0].state,
        RebuildSpaceState::Succeeded,
        "{rebuilt:?}"
    );
    assert_eq!(builder.builds_run(), 2);
    assert!(!real.deployer.platform_changed(space.id).await.unwrap());
    let new_tree = tree_of().await;
    assert_ne!(new_tree, old_tree, "a new tree");
    assert!(
        real.layout
            .environment(&old_tree)
            .join(openseat_exec::env::RECORD_FILE)
            .exists(),
        "the old tree is left for what runs from it"
    );
    assert_eq!(
        &builder.record(&new_tree).unwrap().platform,
        builder.platform()
    );
    let ready = real.ready(space.id);
    assert_eq!(ready.len(), 1);
    let answer = real.get(&ready[0]).await;
    assert_eq!(answer["version"], "3");
    assert_eq!(answer["greeting"], "again");
}

/// Rewrites the platform an environment's record says it was built for,
/// as a host upgrade leaves it. A finished environment is read-only: its
/// directory and its record are opened for the write and closed again.
fn record_another_platform(env: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let record = env.join(openseat_exec::env::RECORD_FILE);
    let mode = |path: &std::path::Path| path.metadata().unwrap().permissions().mode();
    let (dir_mode, file_mode) = (mode(env), mode(&record));
    let set = |path: &std::path::Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set(env, dir_mode | 0o200);
    set(&record, file_mode | 0o200);
    let mut value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&record).unwrap()).unwrap();
    value["platform"]["os_version"] = "0-before-the-upgrade".into();
    std::fs::write(&record, serde_json::to_vec(&value).unwrap()).unwrap();
    set(&record, file_mode);
    set(env, dir_mode);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fastapi_bundle_is_deployed_served_and_replaced_by_real_processes() {
    let dir = tempfile::Builder::new()
        .prefix("osd")
        .tempdir_in("/tmp")
        .unwrap();
    let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
    std::fs::create_dir_all(layout.data_dir()).unwrap();
    let store = Arc::new(openseat_store::testing_postgres::store_at(&layout.database(), 0).await);
    let user = User {
        id: UserId::new(),
        created_at: 0,
        updated_at: 0,
        revision: 1,
        name: "alice".into(),
        email: None,
        role: ServerRole::Publisher,
        password_hash: Some("x".into()),
        must_change_password: false,
        otp_expires_at: None,
        disabled: false,
        mail_off: false,
        email_verified: true,
    };
    store.insert_user(&user).await.unwrap();
    let admin = User {
        id: UserId::new(),
        name: "operator".into(),
        role: ServerRole::Admin,
        ..user.clone()
    };
    store.insert_user(&admin).await.unwrap();
    let keys = Keys::load_or_create(&dir.path().join("keys")).unwrap();
    let backend = ProcessBackend::new(layout.clone(), build_settings());
    let events = EventWriter::start((*store).clone());
    let clock = Arc::new(SystemClock::new());
    let backends = Arc::new(
        Backends::new(
            vec![Named {
                name: common::DEFAULT.to_owned(),
                required: Vec::new(),
                backend: Arc::new(backend.clone()),
            }],
            common::DEFAULT,
            Arc::new(StoreRecords::new(store.clone())),
        )
        .unwrap(),
    );
    let dispatcher = Dispatcher::new(
        backends.clone(),
        clock.clone(),
        Arc::new(events.clone()),
        Arc::new(keys.signer()),
        None,
        DispatchOptions::default(),
    );
    let mut config = config();
    config.timeouts = Default::default();
    config.platform.python_versions = vec![python_version()];
    assert!(std::path::Path::new(PYTHON).exists());
    let deployer = Deployer::new(Parts {
        store: store.clone(),
        backends,
        dispatcher: dispatcher.clone(),
        registry: Arc::new(Registry::builtin().unwrap()),
        sealer: keys.sealer(),
        events: Arc::new(events.clone()),
        clock,
        metrics: None,
        layout: layout.clone(),
        config,
    });
    // A deployer without a Hub lets every space be public, explicitly.
    deployer.set_public_check(openseat_deploy::allow_public());
    deployer.set_unprotected_check(openseat_deploy::allow_unprotected_moves());
    deployer.set_may_deploy(openseat_deploy::allow_deployments());
    let real = Arc::new(Real {
        backend: backend.clone(),
        store,
        events,
        dispatcher,
        deployer,
        user: user.id,
        admin: admin.id,
        layout: layout.clone(),
    });

    // Whatever the scenario does, no process is left behind.
    let outcome = tokio::spawn(scenario(real.clone())).await;
    real.dispatcher.shutdown();
    for listed in backend.list().await.unwrap_or_default() {
        let _ = backend.stop(&listed.instance, Duration::from_secs(2)).await;
    }
    // The environment is read-only; open it so the directory can go.
    let _ = std::process::Command::new("chmod")
        .args(["-R", "u+w"])
        .arg(dir.path())
        .status();
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic.into_panic());
    }
}
